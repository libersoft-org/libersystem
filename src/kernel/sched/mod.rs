// Threads, run queues, and the scheduler.
//
// Each core owns a run queue and a "current thread" slot behind a per-CPU spinlock, and a core
// only ever runs threads out of its own queue. Scheduling is TIMER-PREEMPTIVE round robin with a
// one-tick quantum: once `init()` has armed `PREEMPTION_ENABLED`, `on_timer_preempt` rotates the
// running thread to the back of its core's queue on every tick, and a thread gives the core up
// sooner by calling yield_now(), by blocking in `wait`, or by returning (which exits it). Ring-0
// and ring-3 threads are preempted alike.
//
// Threads DO migrate, and the migration is explicit rather than balanced. Placement onto another
// core is `enqueue_on` plus a wake IPI to that core (`arch::apic::send_wake_ipi`), and a wake is
// wake-side migration: `wake_object` puts the woken thread on the WAKER's run queue, so a thread
// can resume on a different core than it blocked on - see the migration note in `enqueue`. There
// is no load balancer; a legacy runnable thread stays on the core it was placed on until
// it blocks and something wakes it elsewhere. An address space that is live on several cores is
// kept coherent by the synchronous cross-core shootdown in `mem::tlb`, which the same note
// describes. An opt-in SYS_THREAD_START_ON instead records one immutable CPU, honored by every
// enqueue below; existing starts keep their wake-side migration unchanged.
//
// The bootstrap/idle context of each core (the stack the kernel booted on, and
// the AP idle loop) is the fallback that runs when no thread is ready. Its stack
// pointer is saved in CpuSched::idle_sp on the way out and restored on the way in.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use crate::arch;
use crate::object::KernelObject;
use crate::object::address_space::AddressSpace;
use crate::object::domain::Domain;
use crate::object::process::Process;
#[cfg(test)]
use crate::object::rights::Rights;
use crate::object::thread::{Thread, ThreadState, TickRecord};
use crate::sync::SpinLock;

// How the scheduler should treat the outgoing thread when switching away.
#[derive(Clone, Copy)]
enum Disposition {
	// Thread yielded and remains runnable: put it back on the run queue.
	Requeue,
	// Thread has exited: move it aside to be reaped, never run it again.
	Retire,
	// Thread blocked in `wait`: deschedule it without requeueing. It is kept alive
	// by the wait registry (the per-object buckets) and re-enqueued when woken.
	Block,
}

// A FIFO of threads that ALLOCATES NOTHING, because the link lives in the thread.
//
// This was a `VecDeque<Arc<Thread>>`, and the push that grew it ran under the per-CPU scheduler
// lock - asking the kernel heap for memory while a core is locked out of its own scheduler, which is
// asking for a TLB shootdown under that lock, which waits for the very core that is spinning on it.
// The `ALLOC-OK` markers said "bounded by the Domain thread quota", and a bound is not a booking:
// the quota says the queue will never hold a millionth entry and nothing about whether the heap can
// hold its first.
//
// Booking a slot on every core at thread creation was tried and withdrawn - it moved the allocation
// under N locks instead of one. This is the answer the audit named: a thread is in at most one run
// queue at a time (it is running, queued on one core, or blocked), so ONE link in the `Thread` is
// enough, and enqueueing becomes three pointer stores. There is nothing left to allocate, so there
// is nothing left to refuse, and `push` cannot fail.
struct RunQueue {
	head: Option<Arc<Thread>>,
	tail: Option<Arc<Thread>>,
	len: usize,
}

impl RunQueue {
	const fn new() -> Self {
		Self { head: None, tail: None, len: 0 }
	}

	fn is_empty(&self) -> bool {
		self.head.is_none()
	}

	// The queue holds `head` strongly and each thread's link holds the next, so the chain keeps
	// every queued thread alive without a second list to keep in step.
	fn push_back(&mut self, thread: Arc<Thread>) {
		*thread.run_link() = None;
		match self.tail.take() {
			Some(tail) => *tail.run_link() = Some(thread.clone()),
			None => self.head = Some(thread.clone()),
		}
		self.tail = Some(thread);
		self.len += 1;
	}

	fn pop_front(&mut self) -> Option<Arc<Thread>> {
		let head = self.head.take()?;
		match head.run_link().take() {
			Some(next) => self.head = Some(next),
			// The last one out takes the tail with it: a queue with no head has no tail.
			None => self.tail = None,
		}
		self.len -= 1;
		Some(head)
	}
}

struct CpuSchedInner {
	run_queue: RunQueue,
	current: Option<Arc<Thread>>,
	// A thread that just exited on this core, awaiting reap by the next context.
	zombie: Option<Arc<Thread>>,
}

struct CpuSched {
	inner: SpinLock<CpuSchedInner>,
	// Saved stack pointer of this core's idle/bootstrap context.
	idle_sp: AtomicU64,
	// THE DEADLINE OF A BOUNDED DRAIN RUNNING ON THIS CORE, or `NO_DEADLINE`.
	//
	// It lives here and not in `run_until_idle_until`'s locals because of WHERE the decision has to
	// be made. The drain does not get control between reschedules: `reschedule` stashes the pump's
	// stack in the core's IDLE slot rather than requeueing it as a thread, so the pump resumes only
	// when `run_queue.pop_front()` finds nothing. A thread that yields and requeues itself keeps the
	// queue non-empty forever, and the pump never comes back to look at a deadline held in its own
	// frame. That was tried and it hung - the test that hung is
	// `a_bounded_drain_gives_up_on_a_thread_that_keeps_requeueing_itself`, which is what it is for.
	drain_deadline: AtomicU64,
}

impl CpuSched {
	const fn new() -> Self {
		Self { inner: SpinLock::new(CpuSchedInner { run_queue: RunQueue::new(), current: None, zombie: None }), idle_sp: AtomicU64::new(0), drain_deadline: AtomicU64::new(NO_DEADLINE) }
	}

	// Whether a bounded drain on this core has run out of time.
	fn drain_expired(&self) -> bool {
		let deadline = self.drain_deadline.load(Ordering::Acquire);
		deadline != NO_DEADLINE && arch::apic::ticks() >= deadline
	}
}

static SCHED: AtomicPtr<CpuSched> = AtomicPtr::new(core::ptr::null_mut());

// WHY THE RUN QUEUES ARE NOT BOOKED AHEAD, and what was tried.
//
// The `push_back` calls below carry `ALLOC-OK: bounded by the Domain thread quota`, and that marker
// is HONEST ABOUT BEING INCOMPLETE: a bound says the queue will never hold a millionth entry and
// says nothing about whether the heap can hold its first. `SYS_THREAD_START` and every wake reach
// those pushes, so a short heap is a kernel abort reachable from ring 3.
//
// The obvious answer - book a slot on every core when a thread is CREATED, where a refusal can be
// carried - was implemented and REVERTED, because it deadlocks. Reserving takes each core's
// scheduler lock, and asking the heap for memory under that lock is asking for a TLB shootdown under
// it: mapping a new heap page waits for every other core to acknowledge, and a core spinning for the
// lock this one holds never will. Building the larger queue outside the lock and swapping it in
// under it fixes that particular hazard and the suite still stopped, one test further along - the
// mechanism takes N spinlocks on a path reached from a syscall, and that is a scheduling hazard
// whatever the allocation does.
//
// The real answer is the one the audit that raised this named: an INTRUSIVE run queue, where the
// link lives in the `Thread` and enqueue moves pointers rather than growing a container. Then there
// is nothing to book because there is nothing to allocate. That is a rewrite of this file's data
// structure and it is a task rather than a patch - recorded with this evidence, because
// the next person to have the obvious idea should find out here that it was tried.
//
// Measured on aarch64 with eight cores online: the full suite stopped at the seventh test with the
// booking in place, and passes without it.

// Put `thread` on `cpu`'s run queue.
//
// One lock, no allocation, no way to fail - which is what the intrusive queue above bought. Before
// it, this line was `cpu_sched(cpu).inner.lock().run_queue.push_back(..)` holding the lock across a
// push that could reallocate, and the two attempts to make that safe from outside (booking a slot on
// every core at creation, growing the deque outside the lock) are recorded there because both are
// worse than not needing to.
fn enqueue_on(cpu: usize, thread: Arc<Thread>) {
	// Placement is published with the first start claim and can never change. All initial and
	// wake enqueues come here; preemption/yield already requeue on that same executing CPU.
	let cpu = thread.cpu_placement().unwrap_or(cpu);
	// ALLOC-OK: NOTHING IS ALLOCATED - the intrusive `RunQueue` moves pointers, since the link
	// lives in the `Thread` itself. The same marker the requeue path above carries, and it has to
	// be repeated HERE rather than left in the comment block above the function: the gate reads a
	// marker in the comment block that begins inside the function, and everything above `fn` belongs
	// to the previous span. That is why this line was flagged while the identical push at the bottom
	// of this file was not.
	cpu_sched(cpu).inner.lock().run_queue.push_back(thread);
	// WORK PLACED ON ANOTHER CORE COMES WITH A WAKE: that core's timer is a one-shot while it is idle, so
	// its tick is no longer the backstop that picks up work nobody told it about.
	crate::idle::wake_core(cpu);
}

// The same placement WITHOUT the wake, for the remote-spawn test's control alone.
#[cfg(test)]
fn enqueue_on_unwoken(cpu: usize, thread: Arc<Thread>) {
	// ALLOC-OK: the intrusive `RunQueue` moves pointers - the link lives in the `Thread`.
	cpu_sched(cpu).inner.lock().run_queue.push_back(thread);
}

// Allocate the per-core scheduler slots for `count` cores, sized by the MP
// response. Called once by smp::init before any core parks in its idle loop.
pub fn allocate(count: usize) {
	// ALLOC-OK: boot, one run queue per core before any thread exists
	let mut slots: Vec<CpuSched> = Vec::with_capacity(count);
	slots.resize_with(count, CpuSched::new);
	let leaked: &'static mut [CpuSched] = Vec::leak(slots);
	let prev = SCHED.swap(leaked.as_mut_ptr(), Ordering::Release);
	assert!(prev.is_null(), "scheduler slots allocated twice");
}

// The scheduler slot of core `cpu`. The table exists from SMP bring-up on; the
// scheduler is never entered before it (preemption is gated on init()).
fn cpu_sched(cpu: usize) -> &'static CpuSched {
	let base = SCHED.load(Ordering::Acquire);
	assert!(!base.is_null(), "scheduler slots not allocated");
	assert!(cpu < crate::smp::cpu_count(), "cpu id out of range");
	unsafe { &*base.add(cpu) }
}

// A thread blocked in `wait`, parked here (off every run queue) until the object
// it waits on becomes ready or its deadline passes. The Arc keeps the thread
// alive while blocked.
//
// The registry is split for scale: object waits live in WAIT_BUCKETS - an array
// of small per-bucket lists keyed by the object's koid - so waking an object
// locks and scans only that object's bucket, not every blocked thread in the
// system; timed waits additionally register in TIMED_WAITERS, the only list the
// deadline scan and min_deadline touch (most service waits carry no deadline, so
// the timed list stays short). A wake CLAIMS its thread with a Blocked -> Ready
// compare-exchange before enqueueing it, so concurrent wakes through different
// buckets (a wait_any waiter has one entry per object) enqueue the thread exactly
// once; the woken thread removes its own leftover entries when it resumes.
struct BucketWaiter {
	thread: Arc<Thread>,
	koid: u64,
}

// A PERSISTENT entry: this object's wakes are forwarded to that wait set.
//
// The difference from a `BucketWaiter` is its lifetime. A waiter is registered when a thread parks
// and taken out when it wakes; an observer is registered when a member joins a set and taken out
// when it leaves, so a service listening to sixty channels pays sixty registrations once rather
// than sixty per pass. That per-pass cost is what `MAX_CLIENTS` in StorageService is set around.
struct SetObserver {
	member_koid: u64,
	set_koid: u64,
}

// A blocked thread's deadline: an absolute LAPIC tick value. `periodic` marks a
// housekeeping wake (WAIT_PERIODIC): still woken when due, but invisible to
// min_deadline, so run_until_idle settles across it.
struct TimedWaiter {
	thread: Arc<Thread>,
	deadline: u64,
	periodic: bool,
}

const WAIT_BUCKET_COUNT: usize = 64;

static WAIT_BUCKETS: [SpinLock<Vec<BucketWaiter>>; WAIT_BUCKET_COUNT] = [const { SpinLock::new(Vec::new()) }; WAIT_BUCKET_COUNT];
// Bucketed the same way and by the MEMBER's koid, so a wake looks in one place for both kinds.
static SET_OBSERVERS: [SpinLock<Vec<SetObserver>>; WAIT_BUCKET_COUNT] = [const { SpinLock::new(Vec::new()) }; WAIT_BUCKET_COUNT];
// How many observers exist at all, so a wake can skip the lock when no wait set is in use.
//
// `wake_object` is the hottest path in the scheduler - every channel send, every event, every
// process transition goes through it - and taking a second bucket lock on all of them to look for
// observers that a system with no wait sets does not have is a cost paid by everybody for a feature
// nobody is using. It showed up as a cross-core wake taking milliseconds where it takes
// microseconds, which is the one thing the wake IPI exists to prevent.
static OBSERVER_COUNT: AtomicUsize = AtomicUsize::new(0);

// The most wait sets one object's wake will reach. Four is more than anything here needs - a channel
// belongs to one service's set - and it keeps the forwarding on the stack. Enforced at REGISTRATION
// (`register_set_observer`) as well as at delivery, so a set that was told it joined is a set that
// will be woken.
pub const MAX_SETS_PER_OBJECT: usize = 4;
static TIMED_WAITERS: SpinLock<Vec<TimedWaiter>> = SpinLock::new(Vec::new());

fn bucket_of(koid: u64) -> &'static SpinLock<Vec<BucketWaiter>> {
	&WAIT_BUCKETS[(koid % WAIT_BUCKET_COUNT as u64) as usize]
}

fn observers_of(koid: u64) -> &'static SpinLock<Vec<SetObserver>> {
	&SET_OBSERVERS[(koid % WAIT_BUCKET_COUNT as u64) as usize]
}

// Why a member's wakes could not be forwarded to a set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObserveError {
	// This object is already in `MAX_SETS_PER_OBJECT` sets.
	TooManySets,
	// No room to record the registration.
	NoMemory,
}

// Forward `member`'s wakes to `set` until told otherwise. Called by `WaitSet::add`.
//
// Fallible, and the caller must roll back on failure. It used to return `()`: a refused allocation
// printed a warning and returned, `WaitSet::add` - which called it after `members.push` - returned
// `Ok(())`, and `SYS_WAITSET_ADD` answered SUCCESS for a member whose wakes would never reach the
// set. A thread then calling `sys_waitset_wait` with no deadline parks on the set's koid with
// nothing left to rouse it. The readiness scan the old warning appealed to does not rescue that:
// the scan is what happens AFTER a wake, not instead of one.
//
// A warning plus success is the worst of the three answers - the caller cannot see it, cannot
// retry, and the fault presents as a service that is merely slow.
pub fn register_set_observer(member: u64, set: u64) -> Result<(), ObserveError> {
	let mut observers = observers_of(member).lock();
	// The ceiling is enforced HERE, where the registration is made, and not only where the wake is
	// delivered. `wake_object` copies at most `MAX_SETS_PER_OBJECT` set koids into a stack array
	// and warned that the rest would not be woken; nothing counted what was already registered for
	// this member, so five sets could each add the same channel, each be told it worked, and the
	// fifth wait forever. The limit exists for a good reason - it is what keeps the forwarding off
	// the heap, and the allocation it replaced measured 433,645 ns against a 188,821 ns baseline -
	// so the answer is to refuse the fifth `add`, not to raise the ceiling.
	if observers.iter().filter(|observer| observer.member_koid == member).count() >= MAX_SETS_PER_OBJECT {
		return Err(ObserveError::TooManySets);
	}
	if observers.try_reserve(1).is_err() {
		return Err(ObserveError::NoMemory);
	}
	observers.push(SetObserver { member_koid: member, set_koid: set });
	OBSERVER_COUNT.fetch_add(1, Ordering::AcqRel);
	Ok(())
}

pub fn unregister_set_observer(member: u64, set: u64) {
	let mut observers = observers_of(member).lock();
	let before = observers.len();
	observers.retain(|o: &SetObserver| !(o.member_koid == member && o.set_koid == set));
	OBSERVER_COUNT.fetch_sub(before - observers.len(), Ordering::AcqRel);
}

// No-deadline sentinel for `wait`.
pub const NO_DEADLINE: u64 = u64::MAX;

// The kernel address space shared by all kernel threads. Set once at init().
static KERNEL_AS: SpinLock<Option<Arc<AddressSpace>>> = SpinLock::new(None);

// The root resource Domain. Kernel threads are accounted here; it has no quotas,
// so existing behavior is unchanged. Bounded Domains are created explicitly.
static ROOT_DOMAIN: SpinLock<Option<Arc<Domain>>> = SpinLock::new(None);

// The kernel address space's CR3, cached for the scheduler hot path. The
// idle/bootstrap context runs on this; the scheduler restores it when a core goes
// idle so a dead process's page tables are freed while off their own CR3.
static KERNEL_CR3: AtomicU64 = AtomicU64::new(0);

// The kernel's own page-table root - what an S3 entry runs on, since every other root lacks the identity map it
// reinstates, and what a hibernation image's context names.
pub fn kernel_cr3() -> u64 {
	KERNEL_CR3.load(Ordering::Acquire)
}

// Whether the timer ISR may preempt. False until init() completes, so the timer
// fires (and counts ticks) before per-CPU state and the scheduler are ready
// without the preempt path touching either. Set once on the BSP at the end of
// init(), by which point init_smp() has set up per-CPU state on every core.
static PREEMPTION_ENABLED: AtomicBool = AtomicBool::new(false);

// Whether init() has completed: the per-CPU scheduler array is allocated, the kernel
// address space captured, and preemption armed. A secondary core spins on this before
// entering cpu_idle_loop, so it never indexes the scheduler before it exists (the x86
// APs are started after init(); the aarch64 secondaries come up before it).
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
pub fn is_initialized() -> bool {
	PREEMPTION_ENABLED.load(Ordering::Acquire)
}

// WHICH CORE IS ASKING. Public because the NUMA binding needs it to answer "where am I", and that
// question is asked from outside the scheduler - by an allocation that would rather be local.
//
// ONLY VALID ONCE PER-CPU STATE EXISTS, which is why `smp::numa::local_node` gates on the binding
// count before it calls this rather than after.
pub fn current_cpu_id() -> usize {
	arch::percpu::this_cpu().cpu_id() as usize
}

// Capture the kernel address space and create the root Domain so spawned threads
// can reference them. Called on the BSP once per-CPU data is up.
pub fn init() {
	let kernel_as = AddressSpace::kernel();
	KERNEL_CR3.store(kernel_as.cr3(), Ordering::Release);
	*KERNEL_AS.lock() = Some(kernel_as);
	*ROOT_DOMAIN.lock() = Some(Domain::root());
	// Per-CPU state and the scheduler are now up: the timer ISR may preempt.
	PREEMPTION_ENABLED.store(true, Ordering::Release);
	// And an interrupt can say which core it landed on, so each core's idle record starts here.
	crate::idle::init();
	// The timer tick and idle loop now drain the serial ring, so switch serial
	// transmit from synchronous (immediate boot logs) to the asynchronous ring.
	arch::serial::enable_async();
}

// The root (unlimited) resource Domain.
pub fn root_domain() -> Arc<Domain> {
	// ALLOC-OK: an `Option<Arc<Domain>>` out of the guard - a refcount bump.
	ROOT_DOMAIN.lock().clone().expect("scheduler not initialized")
}

// A handle to the kernel address space (shared higher-half kernel mappings).
//
// PUBLIC TO THE TEST BUILD, because a test that needs AN address space to hand to something does not
// always run on a thread. `current_thread()` answers `None` in the runner's own context, and a test
// that reached for it there died on the `expect` rather than on the thing it was checking.
#[cfg(test)]
pub fn kernel_as() -> Arc<AddressSpace> {
	// ALLOC-OK: an `Option<Arc<AddressSpace>>` out of the guard - a refcount bump.
	KERNEL_AS.lock().clone().expect("scheduler not initialized")
}

// Create a kernel thread on the current core's run queue.
#[cfg(test)]
pub fn spawn(entry: extern "C" fn(u64), arg: u64) -> Arc<Thread> {
	spawn_on(current_cpu_id(), entry, arg)
}

// Create a kernel thread on a specific core's run queue. The thread gets its own
// single-thread process in the kernel address space, accounted to the root
// Domain - so a kernel thread's table is reclaimed when the thread is reaped.
// A remote target core is kicked with a wake IPI, so a halted core picks the
// thread up immediately instead of on its next timer tick.
// Mark a thread STARTED and put it on `cpu`'s run queue, exactly once.
//
// Every first enqueue goes through here, because doing it by hand is what broke the live-thread
// count. `spawn_on`, `spawn_in`, `thread_create` and `start_thread` called `enqueue_on` directly and
// never set `started`, so a thread that ran and exited was counted out TWICE: once by `sched::exit`,
// and again by `Thread::drop`, which compensates for threads that never started by looking at
// exactly this flag. The process's live count could then underflow, and `start_thread` had the other
// half of the same problem - with no `try_start` a second call enqueued one thread's intrusive link
// onto the run queue twice, which corrupts it.
//
// Returns false when the thread was already started, so a repeat is a no-op rather than damage.
fn start_and_enqueue(cpu: usize, thread: Arc<Thread>) -> bool {
	if !thread.try_start() {
		return false;
	}
	// ALLOC-OK: NOTHING IS ALLOCATED. The intrusive `RunQueue` moves pointers - the link lives in
	// the `Thread` - so this cannot allocate and cannot fail.
	enqueue_on(cpu, thread);
	true
}

#[cfg(test)]
pub fn spawn_on(cpu: usize, entry: extern "C" fn(u64), arg: u64) -> Arc<Thread> {
	spawn_on_maybe_waking(cpu, entry, arg, true)
}

// The same spawn WITHOUT the wake, so a test can measure the trip both ways on the machine it is
// running on.
//
// It exists because measuring the wake against a fixed number does not survive emulation. The test
// that owns this property first compared a wall-clock trip against 4 ms, which closed under TCG -
// a woken trip there costs milliseconds, because every guest instruction costs about twenty-five
// times what it does natively. Counting TICK BOUNDARIES replaced it and inherited a weaker form of
// the same assumption: boundary-counting discriminates only while a trip is SHORTER than a tick, and
// at 100 Hz a cross-core spawn on an oversubscribed emulated machine can exceed 10 ms - at which
// point a working IPI crosses a boundary every time too, and the test fails on a kernel with nothing
// wrong with it. Measured 2026-08-27 on aarch64 gicv2 at 4 cores.
//
// A CONTROL CANCELS WHAT A BUDGET HAS TO GUESS. Both trips pay the same emulator, the same host
// load and the same scheduler; the only difference between them is the thing being measured.
#[cfg(test)]
pub fn spawn_on_unwoken(cpu: usize, entry: extern "C" fn(u64), arg: u64) -> Arc<Thread> {
	spawn_on_maybe_waking(cpu, entry, arg, false)
}

#[cfg(test)]
fn spawn_on_maybe_waking(cpu: usize, entry: extern "C" fn(u64), arg: u64, wake: bool) -> Arc<Thread> {
	let process = Process::new(kernel_as(), root_domain()).expect("out of memory for a kernel thread's process");
	// A KERNEL thread. Nothing here has a caller that could carry a refusal back to
	// somebody who could act on it - these are boot-time and test-time spawns - so an
	// out-of-frames says so and stops. The userspace-reachable path is `thread_create`
	// below, and that one returns None.
	let thread = Thread::new(entry, arg, process).expect("out of memory for a kernel thread stack");
	if wake {
		start_and_enqueue(cpu, thread.clone());
	} else if thread.try_start() {
		enqueue_on_unwoken(cpu, thread.clone());
	}
	thread
}

// Create a kernel thread on the current core, pre-seeded with a handle to
// `object` (delivered to the thread as its bootstrap-handle argument).
#[cfg(test)]
pub fn spawn_with_object(entry: extern "C" fn(u64), object: Arc<dyn KernelObject>, rights: Rights) -> Arc<Thread> {
	let thread = prepare_with_object(entry, object, rights);
	start_thread(&thread);
	thread
}

// Build a thread WITHOUT queueing it to run - the kernel-side twin of the userspace start gate
// (`process_prepare` / `process_release`), where a pipeline's stages must all exist before any
// of them runs. Split out of `spawn_with_object` rather than added beside it, so the two cannot
// drift in how a thread is constructed.
#[cfg(test)]
pub fn prepare_with_object(entry: extern "C" fn(u64), object: Arc<dyn KernelObject>, rights: Rights) -> Arc<Thread> {
	prepare_with_object_for(entry, object, rights, None)
}

// The same, for a thread that is going to be started on a NAMED cpu.
//
// The cpu is given HERE rather than at `start_thread_on`, because the kernel stack is allocated while
// the thread is built - so a caller that names the core afterwards has already put the stack in the
// creating core's node. That is the defect M3's third bullet describes, and this is the seam that
// closes it: the placement decision reaches the allocation that depends on it.
#[cfg(test)]
pub fn prepare_with_object_for(entry: extern "C" fn(u64), object: Arc<dyn KernelObject>, rights: Rights, cpu: Option<usize>) -> Arc<Thread> {
	let process = Process::new(kernel_as(), root_domain()).expect("out of memory for a kernel thread's process");
	let arg = process.install(object, rights).expect("out of memory for a kernel thread's bootstrap handle");
	Thread::new_for_cpu(entry, arg, process, cpu).expect("out of memory for a kernel thread stack")
}

// A process of its own, and every thread put into it shares one handle table.
//
// `prepare_with_object` gives each thread a process of its own, which is what a kernel thread
// usually wants and exactly what a test of two threads racing over one table must not have: the
// races the capability model is about - a close arriving between a take and its send, two receivers
// naming one message - only exist between threads that share the table they are racing over.
#[cfg(test)]
pub fn prepare_shared_process(object: Arc<dyn KernelObject>, rights: Rights) -> (Arc<Process>, u64) {
	prepare_shared_process_in(root_domain(), object, rights)
}

// The same, accounted to a Domain of the caller's choosing - which is how a test puts a destination
// at its handle quota without limiting the root Domain every other test is using.
#[cfg(test)]
pub fn prepare_shared_process_in(domain: Arc<Domain>, object: Arc<dyn KernelObject>, rights: Rights) -> (Arc<Process>, u64) {
	let process = Process::new(kernel_as(), domain).expect("out of memory for a shared process");
	let handle = process.install(object, rights).expect("out of memory for a bootstrap handle");
	(process, handle)
}

// A thread in an already-existing process. See `prepare_shared_process`.
#[cfg(test)]
pub fn prepare_in_process(entry: extern "C" fn(u64), argument: u64, process: &Arc<Process>) -> Arc<Thread> {
	Thread::new(entry, argument, process.clone()).expect("out of memory for a kernel thread stack")
}

// The same, for a thread that is going to be started on a NAMED core - so two threads of ONE process
// can race a shared handle table on two cores rather than taking turns on one.
//
// The cpu is given here for the reason `prepare_with_object_for` states: the kernel stack is
// allocated while the thread is built, so naming the core afterwards has already put the stack in
// the creating core's node.
#[cfg(test)]
pub fn prepare_in_process_on(cpu: usize, entry: extern "C" fn(u64), argument: u64, process: &Arc<Process>) -> Arc<Thread> {
	Thread::new_for_cpu(entry, argument, process.clone(), Some(cpu)).expect("out of memory for a kernel thread stack")
}

// Release a prepared thread onto a NAMED core's run queue.
//
// The placement half of the NUMA contract, and the only way to ask for one: `start_thread` puts a
// thread on the current core, which is what ordinary spawning does and keeps doing. A caller that
// wants a specific core has to say so, which is what makes "this thread ran on node 1" checkable
// rather than hoped for.
//
// AND THE CORE IS WOKEN (`enqueue_on`): its timer is a one-shot while it is idle, so the tick is no longer
// the backstop that picks up work nobody told it about.
#[cfg(test)]
pub fn start_thread_on(cpu: usize, thread: &Arc<Thread>) -> bool {
	start_and_enqueue(cpu, thread.clone())
}

// HOLD core `cpu`'s scheduler lock until `release` is raised, answering TLB shootdowns meanwhile as any
// spin with interrupts masked must. For the test that proves a port range's revocation round needs no
// lock of the core it revokes on: its service step reads only that core's own record.
#[cfg(all(test, target_arch = "x86_64"))]
pub fn hold_run_queue_lock(cpu: usize, held: &core::sync::atomic::AtomicBool, release: &core::sync::atomic::AtomicBool) {
	let guard = cpu_sched(cpu).inner.lock();
	held.store(true, Ordering::Release);
	while !release.load(Ordering::Acquire) {
		crate::mem::tlb::service_pending();
		core::hint::spin_loop();
	}
	drop(guard);
}

// Release a prepared thread onto the run queue.
#[cfg(test)]
pub fn start_thread(thread: &Arc<Thread>) {
	start_and_enqueue(current_cpu_id(), thread.clone());
}

// Create a kernel thread accounted to `domain` on the current core, enforcing the
// Domain's thread quota. Returns None (spawning nothing) if the Domain is at its
// thread cap - a clean refusal rather than a crash.
#[cfg(test)]
pub fn spawn_in(domain: Arc<Domain>, entry: extern "C" fn(u64), arg: u64) -> Option<Arc<Thread>> {
	let process = Process::new(kernel_as(), domain)?;
	let thread = Thread::new_in(entry, arg, process)?;
	start_and_enqueue(current_cpu_id(), thread.clone());
	Some(thread)
}

// Create a new process with its own address space, accounted to `domain`. Returns None if the
// Domain's memory limit has no room for the address space's page tables, or if no frame is
// available for its top-level table.
pub fn process_create(domain: Arc<Domain>) -> Option<Arc<Process>> {
	let address_space = AddressSpace::create_in(&domain)?;
	Process::new(address_space, domain)
}

// Create a thread in an existing `process` on the current core's run queue. The
// thread shares the process's address space and handle table with its siblings.
pub fn thread_create(process: Arc<Process>, entry: extern "C" fn(u64), arg: u64) -> Option<Arc<Thread>> {
	let thread = Thread::new(entry, arg, process)?;
	start_and_enqueue(current_cpu_id(), thread.clone());
	Some(thread)
}

// Create a thread in `process` but leave it suspended - off every run queue - and
// enforce the process Domain's thread quota. The thread does not run until
// thread_start enqueues it. Returns None (charging nothing) if the Domain is at
// its thread cap. The userspace spawn path builds a process's initial thread this
// way so process_create / thread_create / thread_start stay separate, capability-
// gated steps.
pub fn thread_create_suspended(process: Arc<Process>, entry: extern "C" fn(u64), arg: u64) -> Option<Arc<Thread>> {
	Thread::new_in(entry, arg, process)
}

// Enqueue a previously-suspended thread onto the current core's run queue, exactly
// once. Returns false if the thread was already started, so a repeated call is a
// safe no-op rather than a double-enqueue.
pub fn thread_start(thread: Arc<Thread>) -> bool {
	thread_start_with_placement(thread, None)
}

// A persistent, opt-in placement. A CPU that never came online is refused before the start claim,
// leaving the suspended thread intact. Online CPUs are not removed by this kernel; suspend parks
// and restores the same cores without removing them from its online set.
pub fn thread_start_on(thread: Arc<Thread>, cpu: usize) -> bool {
	if cpu >= crate::smp::cpu_count() || !crate::smp::is_online(cpu) {
		return false;
	}
	thread_start_with_placement(thread, Some(cpu))
}

fn thread_start_with_placement(thread: Arc<Thread>, cpu: Option<usize>) -> bool {
	// THROUGH THE PROCESS, so the check and the claim are one operation. A bare `try_start` answers
	// "has this thread been started before" and says nothing about whether its process is still
	// alive; `claim_thread_start` takes the same lock teardown publishes under, so a termination
	// cannot complete between the two.
	if !thread.process().claim_thread_start(&thread, cpu) {
		return false;
	}
	thread.set_state(ThreadState::Ready);
	// `try_start` was already claimed above, so this enqueues directly rather than through
	// `start_and_enqueue` - which would refuse, the flag being set.
	//
	// ALLOC-OK: NOTHING IS ALLOCATED. The intrusive `RunQueue` moves pointers - the link lives in
	// the `Thread` - so this cannot allocate and cannot fail.
	enqueue_on(current_cpu_id(), thread);
	true
}

// Yield the current core to the next ready thread, if any.
pub fn yield_now() {
	reschedule(Disposition::Requeue);
	// A cooperative kill point: if this thread's process was terminated while it
	// was descheduled (by a fault or a Domain kill), exit now instead of resuming.
	// The current-thread Arc must be released before exit(): exit() never returns,
	// so holding the Arc across it would leak a reference and pin the thread,
	// keeping its slot from ever being refunded.
	let killed = current_thread().map_or(false, |thread| thread.process().is_killed());
	if killed {
		exit();
	}
}

// The thread currently running on this core, if any (None in the idle context).
pub fn current_thread() -> Option<Arc<Thread>> {
	cpu_sched(current_cpu_id()).inner.lock().current.clone()
}

// Terminate the calling thread. Never returns.
pub fn exit() -> ! {
	// If this is the last live thread of its process, the process has now terminated:
	// mark it so a holder of its handle waiting on the process-terminated signal wakes.
	// Scoped so the thread Arc is released before we retire - exit() never returns, and
	// holding the Arc across it would pin the thread and keep its slot from being
	// refunded.
	{
		if let Some(thread) = current_thread() {
			// Exactly one thread gets `true` here, whichever order they arrive in - see
			// `thread_exited`. This was a snapshot count of the OTHER live threads, which
			// two threads exiting together both read as non-zero.
			if thread.process().thread_exited() {
				thread.process().mark_exited();
			}
		}
	}
	reschedule(Disposition::Retire);
	// The scheduler always switches away from a retiring thread; reaching here
	// would mean it failed to, so halt rather than run on a corrupt stack.
	arch::halt_loop()
}

// Block the calling thread until woken: register it in the wait registry keyed on
// `koid` (the object whose readiness will wake it) with an absolute tick
// `deadline` (NO_DEADLINE for none), then deschedule. Returns once the thread has
// been woken by wake_object(koid) or check_deadlines() and rescheduled onto a
// core. The caller re-checks its wait condition after each return (a condition-
// variable loop), so spurious or early wakes are harmless.
//
// Holding the current-thread Arc across reschedule(Block) is safe: unlike exit()
// and the fault longjmp, reschedule(Block) RETURNS when the thread is woken, so
// the Arc's destructor still runs normally.
pub fn block_on(koid: u64, deadline: u64) {
	block_on_flagged(koid, deadline, false, || false);
}

// block_on with the periodic marker and a readiness re-check. `ready` is re-evaluated
// AFTER the thread has registered in the wait buckets, closing the classic wait/wake
// race: the caller checks readiness first (interrupts on), then calls this to block, so
// a wake landing in the window between that check and the registration below would scan
// the object's bucket without finding the not-yet-registered thread and be lost. By
// re-checking once registered, a readiness change (and its wake) in that window is
// caught here and the park is aborted. The periodic marker is a housekeeping deadline
// that never counts as pending progress (see TimedWaiter::periodic).
// Make room for one bucket registration, and one timed registration when there is a deadline.
//
// Answers false when the heap will not give it, which is the caller's cue to not park at all.
// Reserving is not the same as pushing: the capacity stays with the vector, so the push that
// follows - with interrupts masked - cannot allocate and cannot fail.
fn reserve_wait_slots(koid: u64, deadline: u64) -> bool {
	reserve_buckets(&[koid]) && (deadline == NO_DEADLINE || TIMED_WAITERS.lock().try_reserve(1).is_ok())
}

// Room for one registration per koid, counted PER BUCKET.
//
// `try_reserve(n)` is measured against the vector's own length, not against the calls before it: it
// means "have room for n more than you hold", so asking for one four times asks for the same one
// place four times. `block_on_any` did exactly that - one `try_reserve(1)` per koid - and then
// pushed once per koid, and `bucket_of` is `koid % WAIT_BUCKET_COUNT`. Two koids in one bucket and
// the second push allocates.
//
// Where it allocates is the point: after `disable_interrupts` and after `begin_park`, on the heap
// the reservation exists to keep out. And it is not contrived to reach - koids are handed out in
// sequence and there are 64 buckets, so a set of eight collides by accident about a third of the
// time.
fn reserve_buckets(koids: &[u64]) -> bool {
	let mut wanted: [usize; WAIT_BUCKET_COUNT] = [0; WAIT_BUCKET_COUNT];
	for &koid in koids {
		wanted[(koid % WAIT_BUCKET_COUNT as u64) as usize] += 1;
	}
	for (index, &count) in wanted.iter().enumerate() {
		if count != 0 && WAIT_BUCKETS[index].lock().try_reserve(count).is_err() {
			return false;
		}
	}
	true
}

// HOW MANY FREEZES ARE IN EFFECT: the syscall return path reads the current process's flag only while this is not
// zero, so the thread that is not frozen pays one load for a sleep that is not happening.
static FREEZES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

pub fn freeze_began() {
	FREEZES.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
}

pub fn freeze_ended() {
	FREEZES.fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
}

// PARK THE CURRENT THREAD WHILE ITS PROCESS IS FROZEN - until the thaw wakes it on the process's koid, or a kill ends
// it. Holds no lock and is called only where the caller holds none: the syscall return and the preemption point.
pub fn park_if_frozen() {
	if FREEZES.load(core::sync::atomic::Ordering::Acquire) == 0 {
		return;
	}
	let Some(thread) = current_thread() else { return };
	let process = thread.process().clone();
	drop(thread);
	let koid = process.header().koid();
	while process.is_frozen() && !process.is_killed() {
		let ready = {
			let process = process.clone();
			move || !process.is_frozen() || process.is_killed()
		};
		block_on_flagged(koid, NO_DEADLINE, false, ready);
	}
}

pub fn block_on_flagged<F: Fn() -> bool>(koid: u64, deadline: u64, periodic: bool, ready: F) {
	let thread = match current_thread() {
		Some(t) => t,
		None => return,
	};
	// Interrupts stay masked from arming to the switch: a timer preemption between
	// the Blocked store and the park would requeue the thread as Ready and break a
	// waker's claim. reschedule re-disables and, having captured the masked state,
	// leaves interrupts off when the thread resumes; the original state is restored
	// after the cleanup below.
	// Room for the registration BEFORE anything is committed, and before interrupts go off.
	//
	// The pushes below are on the path a `wait` syscall takes, with interrupts masked and a thread
	// half-parked - and an infallible `push` on a short heap ABORTS the kernel. Reserving first
	// turns that into an early return: the caller's condition loop re-checks and calls again, which
	// is a spin rather than a dead machine. It also cannot fail later, because the capacity is
	// already there.
	if !reserve_wait_slots(koid, deadline) {
		return;
	}
	let saved_if = arch::interrupts_enabled();
	arch::disable_interrupts();
	thread.begin_park();
	// Register under the koid even when it is 0 (nothing will wake it by object):
	// the bucket entry's Arc is what keeps a blocked thread alive off every run
	// queue, deadline or not.
	// UNDER THE LOCK THAT OWNS THE CAPACITY.
	//
	// `reserve_wait_slots` above books room, but capacity belongs to the VECTOR and not to the
	// caller that asked for it: it releases every lock before interrupts are disabled, so another
	// core can consume the room in between. The push then allocated - with interrupts masked and
	// this thread already marked blocked - and a short heap ended the kernel from an ordinary wait
	// syscall. Reserving again while holding the same lock the push takes is what makes the push
	// allocation-free rather than merely likely to be; the up-front reservation stays, because
	// failing early is cheaper than unwinding a half-built park.
	let registered = {
		let mut bucket = bucket_of(koid).lock();
		match bucket.try_reserve(1) {
			Ok(()) => {
				bucket.push(BucketWaiter { thread: thread.clone(), koid });
				true
			}
			Err(_) => false,
		}
	};
	if !registered {
		// Nothing was registered, so no waker can hold a claim on this thread: reclaim the park and
		// return without blocking. The caller's condition loop re-checks and comes back, which is
		// exactly what it does after a spurious wake.
		if thread.try_claim_wake() {
			thread.set_state(ThreadState::Running);
		}
		if saved_if {
			arch::enable_interrupts();
		}
		return;
	}
	if deadline != NO_DEADLINE {
		let mut timed = TIMED_WAITERS.lock();
		if timed.try_reserve(1).is_ok() {
			timed.push(TimedWaiter { thread: thread.clone(), deadline, periodic });
		}
		drop(timed);
		// ON THE LIST FIRST, then the BSP asked: it is the one core that expires deadlines, and it may be
		// asleep past this one.
		crate::idle::deadline_armed(deadline);
		// A deadline that cannot be recorded is a wait without a timeout rather than a dead kernel.
		// The waiter is registered on the object either way, so a wake still arrives; only the
		// timeout is lost, and the caller's loop is written to re-check regardless.
	}
	// Re-check now that we are registered. If the object became ready in the race
	// window AND we can reclaim ourselves (try_claim_wake wins the Blocked -> Ready
	// race), abort the park - the caller's condition loop re-checks and proceeds. If
	// try_claim_wake loses, a waker already claimed us and is enqueueing us (it spins
	// for our parked SP), so we must fall through and complete the park to release it.
	if ready() && thread.try_claim_wake() {
		thread.set_state(ThreadState::Running);
		bucket_of(koid).lock().retain(|w: &BucketWaiter| !Arc::ptr_eq(&w.thread, &thread));
		if deadline != NO_DEADLINE {
			TIMED_WAITERS.lock().retain(|w: &TimedWaiter| !Arc::ptr_eq(&w.thread, &thread));
		}
		if saved_if {
			arch::enable_interrupts();
		}
		return;
	}
	reschedule(Disposition::Block);
	// Woken and resumed: remove whatever entries this wait left behind (the waker
	// removed only the one it claimed through).
	bucket_of(koid).lock().retain(|w: &BucketWaiter| !Arc::ptr_eq(&w.thread, &thread));
	if deadline != NO_DEADLINE {
		TIMED_WAITERS.lock().retain(|w: &TimedWaiter| !Arc::ptr_eq(&w.thread, &thread));
	}
	if saved_if {
		arch::enable_interrupts();
	}
}

// Block the calling thread until ANY of `koids` becomes ready (or `deadline`
// passes): register it once per koid, so a wake on any of them returns it. The
// caller re-checks which object is actually ready after each wake (the wait_any
// condition loop), so an early or spurious wake just re-blocks.
pub fn block_on_any<F: Fn() -> bool>(koids: &[u64], deadline: u64, periodic: bool, ready: F) {
	let thread = match current_thread() {
		Some(t) => t,
		None => return,
	};
	// As in `block_on_flagged`: every bucket this will register in gets its room first, so no push
	// below can meet a short heap with interrupts off and a half-parked thread.
	if !reserve_buckets(koids) {
		return;
	}
	if deadline != NO_DEADLINE && TIMED_WAITERS.lock().try_reserve(1).is_err() {
		return;
	}
	let saved_if = arch::interrupts_enabled();
	arch::disable_interrupts();
	thread.begin_park();
	// UNDER THE LOCK THAT OWNS THE CAPACITY - see the same reasoning in `block_on_flagged`. The
	// up-front `reserve_buckets` releases each lock before the park begins, so the room it booked
	// can be taken by another core; only a reservation held across the push is a booking.
	let mut registered = 0usize;
	for &koid in koids {
		let mut bucket = bucket_of(koid).lock();
		if bucket.try_reserve(1).is_err() {
			break;
		}
		bucket.push(BucketWaiter { thread: thread.clone(), koid });
		registered += 1;
	}
	if registered != koids.len() {
		// A PARTIAL registration is not a wait: a wake on one of the koids that did get registered
		// would return while the others were never watched. Take the entries back and reclaim the
		// park - unless a waker has already claimed this thread through one of them, in which case
		// it is spinning for a parked SP and the park has to be completed to release it.
		for &koid in &koids[..registered] {
			bucket_of(koid).lock().retain(|w: &BucketWaiter| !Arc::ptr_eq(&w.thread, &thread));
		}
		if thread.try_claim_wake() {
			thread.set_state(ThreadState::Running);
			if saved_if {
				arch::enable_interrupts();
			}
			return;
		}
	}
	if deadline != NO_DEADLINE {
		let mut timed = TIMED_WAITERS.lock();
		if timed.try_reserve(1).is_ok() {
			timed.push(TimedWaiter { thread: thread.clone(), deadline, periodic });
		}
		drop(timed);
		crate::idle::deadline_armed(deadline);
	}
	// Register-then-recheck, closing the wait/wake race across the whole set (see
	// block_on_flagged): if any object became ready in the window since the caller's
	// pre-check and we reclaim ourselves, abort the park.
	if ready() && thread.try_claim_wake() {
		thread.set_state(ThreadState::Running);
		for &koid in koids {
			bucket_of(koid).lock().retain(|w: &BucketWaiter| !Arc::ptr_eq(&w.thread, &thread));
		}
		if deadline != NO_DEADLINE {
			TIMED_WAITERS.lock().retain(|w: &TimedWaiter| !Arc::ptr_eq(&w.thread, &thread));
		}
		if saved_if {
			arch::enable_interrupts();
		}
		return;
	}
	reschedule(Disposition::Block);
	for &koid in koids {
		bucket_of(koid).lock().retain(|w: &BucketWaiter| !Arc::ptr_eq(&w.thread, &thread));
	}
	if deadline != NO_DEADLINE {
		TIMED_WAITERS.lock().retain(|w: &TimedWaiter| !Arc::ptr_eq(&w.thread, &thread));
	}
	if saved_if {
		arch::enable_interrupts();
	}
}

// Wake every thread blocked on object `koid`: claim each matching waiter in the
// object's bucket (the Blocked -> Ready compare-exchange - so a thread waiting on
// several objects at once is enqueued exactly once even when they fire together),
// remove the claimed entries, and enqueue the threads. Entries the thread left in
// other buckets are removed by the thread itself when it resumes.
// Claim and enqueue every thread waiting on `koid`, in bounded batches.
//
// The batch is what makes this allocation-free: waking is what a send, a close and a timer expiry
// all do, and building a vector of the claimed threads meant a short heap could abort the kernel on
// an ordinary event. Sixteen at a time also keeps the bucket lock held for a bounded stretch, which
// the previous shape did not.
fn drain_bucket_into_run_queue(koid: u64, cause: u8) {
	loop {
		let mut batch: [Option<Arc<Thread>>; 16] = [const { None }; 16];
		let taken = {
			let mut bucket = bucket_of(koid).lock();
			let mut taken = 0usize;
			bucket.retain(|w: &BucketWaiter| {
				if taken < batch.len() && w.koid == koid && w.thread.try_claim_wake() {
					batch[taken] = Some(w.thread.clone());
					taken += 1;
					return false;
				}
				true
			});
			taken
		};
		if taken == 0 {
			return;
		}
		for slot in batch.iter_mut().take(taken) {
			if let Some(thread) = slot.take() {
				enqueue(thread, cause);
			}
		}
	}
}

pub fn wake_object(koid: u64) {
	wake_object_for(koid, perfbuf::WOKEN_BY_OTHER);
}

// A wake whose cause the frame account records: a channel send says MESSAGE, and everything that
// calls plain `wake_object` - a close, an event, an interrupt, a timer object - is OTHER.
pub fn wake_object_for(koid: u64, cause: u8) {
	// The sets watching this object, collected before anything is woken and NOT removed - an
	// observer outlives the wake, which is the whole difference between it and a waiter.
	// Into a fixed array, allocating NOTHING.
	//
	// This collected into a `Vec` - a kernel heap allocation on the hottest path in the scheduler,
	// taken on every wake the moment any wait set exists. It was measured rather than reasoned
	// about: a storage service with sixty-two clients answered a round trip in 189 us with no set,
	// and 425 us with a set merely POPULATED and the waiting still done the old way. The waiting
	// mechanism was never the cost; this allocation was.
	//
	// An object in more sets than this array holds keeps the sets past the limit un-woken, which is
	// a wait that only fires when something else happens - said out loud rather than silently,
	// because that is a fault that looks like a slow service.
	let mut sets: [u64; MAX_SETS_PER_OBJECT] = [0; MAX_SETS_PER_OBJECT];
	let mut set_count = 0usize;
	if OBSERVER_COUNT.load(Ordering::Acquire) != 0 {
		let observers = observers_of(koid).lock();
		for observer in observers.iter().filter(|o| o.member_koid == koid) {
			if set_count == sets.len() {
				crate::serial_println!("sched: WARNING: object {koid} is in more than {} wait sets; the rest will not be woken", sets.len());
				break;
			}
			sets[set_count] = observer.set_koid;
			set_count += 1;
		}
	}
	// Bounded batches, and no allocation on a wake path.
	//
	// It built a `Vec` of the threads it had claimed, under the bucket lock, with an infallible
	// `push`: waking is what a send, a close and a timer expiry all do, so a short heap turned an
	// ordinary event into a kernel abort. A fixed batch takes what it can, drops the lock, enqueues,
	// and comes back for more - which also shortens the time the bucket is held.
	drain_bucket_into_run_queue(koid, cause);
	// One level, never a chain: a set may not contain a set, so a set's own wake reaches threads
	// only. `WaitSet::add` is where that is refused.
	for &set in sets.iter().take(set_count) {
		// Same shape, same reason: a set's wake enqueues through the bounded drain rather than
		// collecting into a vector under the lock.
		drain_bucket_into_run_queue(set, cause);
	}
}

// Wake one specific thread if it is currently blocked: claim and enqueue it. A
// no-op if the thread is not blocked (already running or ready), so it cannot be
// double-enqueued. Signal delivery calls this for every thread of the target
// process, so a blocked thread wakes and observes the kill / stop / continue at
// its next scheduling point. The thread's registry entries are removed by the
// thread itself when it resumes.
pub fn wake_thread(thread: &Arc<Thread>) {
	if thread.try_claim_wake() {
		enqueue(thread.clone(), perfbuf::WOKEN_BY_OTHER);
	}
}

// Wake every blocked thread whose deadline has passed (timed out). Called at the
// scheduler's idle points and by the timer path. Scans only the timed list -
// waits without a deadline (most service waits) never appear here.
pub fn check_deadlines() {
	let now = arch::apic::ticks();
	// Bounded batches, for the reason the bucket drain gives: this runs from the timer path, and a
	// vector built there could meet a short heap and abort the kernel on a tick.
	loop {
		let mut batch: [Option<Arc<Thread>>; 16] = [const { None }; 16];
		let taken = {
			let mut timed = TIMED_WAITERS.lock();
			let mut taken = 0usize;
			timed.retain(|w: &TimedWaiter| {
				if taken < batch.len() && w.deadline <= now && w.thread.try_claim_wake() {
					batch[taken] = Some(w.thread.clone());
					taken += 1;
					return false;
				}
				true
			});
			taken
		};
		if taken == 0 {
			return;
		}
		for slot in batch.iter_mut().take(taken) {
			if let Some(thread) = slot.take() {
				enqueue(thread, perfbuf::WOKEN_BY_DEADLINE);
			}
		}
	}
}

// The earliest finite deadline that represents pending PROGRESS - periodic
// housekeeping wakes (WAIT_PERIODIC) are excluded, so a service that ticks forever
// never keeps run_until_idle from settling. Expired periodic waits are still woken
// by check_deadlines wherever the scheduler runs it.
fn min_deadline() -> Option<u64> {
	TIMED_WAITERS.lock().iter().filter(|w: &&TimedWaiter| !w.periodic).map(|w: &TimedWaiter| w.deadline).min()
}

// THE EARLIEST DEADLINE OF ANY KIND, progress and housekeeping alike: what the halted BSP's one-shot must
// wake for, since it is the one core that runs `check_deadlines`. `min_deadline` still decides what counts
// as progress; this decides when the BSP wakes.
pub fn earliest_deadline() -> Option<u64> {
	TIMED_WAITERS.lock().iter().map(|w: &TimedWaiter| w.deadline).min()
}

// Make a woken thread runnable on its immutable placement, or on the waker for a legacy start.
fn enqueue(thread: Arc<Thread>, cause: u8) {
	// A freshly claimed thread may still be completing its switch away: the block
	// path zeroes the saved stack pointer before parking and the context switch
	// writes the real value as its very first store. Wait for that store, so no
	// core can ever switch into a half-parked thread. Bounded: the blocker runs
	// its arm-to-switch sequence with interrupts masked, so it cannot stall.
	while thread.kstack_ptr_load() == 0 {
		core::hint::spin_loop();
	}
	thread.set_state(ThreadState::Ready);
	// THE FRAME ACCOUNT'S WAKE RECORD, while a measurement is armed; otherwise one test of the flag. It names the core the
	// thread is queued on - its placement where it has one, as `enqueue_on` decides below - and not the waker's.
	if crate::perf::armed() {
		crate::perf::wake(&thread, cause, thread.cpu_placement().unwrap_or(current_cpu_id()));
	}
	// Without explicit placement, the WAKER's run queue, so a thread can resume on a different core
	// than it left. That is migration, and it is deliberate: it puts the thread where the
	// data that woke it is warm, and it needs no balancer.
	//
	// It is written down here because parts of this kernel were built as though migration
	// did not happen, and the difference matters for anything a thread carries per-CPU.
	// What has been checked to survive it:
	//
	//   - the saved stack pointer, published with a release above and read with an
	//     acquire, so a core resuming a thread sees a complete register frame;
	//   - the kernel stack, which is the thread's own mapped range and not per-CPU;
	//   - `KERNEL_RSP`, reloaded from the incoming thread on every switch rather than
	//     being a property of the core;
	//   - the interrupt state, restored by the guard that took it, which is now pinned to
	//     one CPU so it cannot be dropped on another.
	//
	// AND THE TLB, which this note used to list as the thing that did NOT survive migration:
	// "an address space live on two cores has no shootdown" was true when it was written and is
	// not now. `mem::tlb::shootdown` flushes the WHOLE translation buffer on every other online
	// core and WAITS for each to acknowledge, and the page-table paths call it after the entries
	// are gone and BEFORE the frames they named are handed back to the allocator - so a thread
	// that migrated away leaves no translation another core could still use once the memory is
	// reused. It is deliberately blunt, and the waiting is the correctness argument. What remains
	// open there is refinement, not safety: a per-address-space active-CPU mask (flush only the
	// cores the space has run on) and per-page invalidation instead of the whole buffer.
	// ALLOC-OK: NOTHING IS ALLOCATED. The intrusive `RunQueue` above moves pointers - the link lives in the `Thread` - so this cannot allocate and cannot fail. The marker used to say "bounded by the Domain thread quota", which is the argument this file was rewritten to disprove: a bound is not a booking. The reason it is safe is the data structure, and saying so keeps the old argument from coming back.
	enqueue_on(current_cpu_id(), thread);
}

// An optional hook the BSP runs while idle-spinning for the next timed wakeup. It
// keeps a polled input source (the serial console) responsive while the scheduler
// waits out a progress deadline. Set once at boot (a bare fn pointer stored as an
// integer).
static IDLE_HOOK: AtomicU64 = AtomicU64::new(0);

// EVERY BLOCKED THREAD AND WHAT IT IS WAITING FOR, on the serial line.
//
// The scheduler knows this and nothing could ask it. When a thread does not come back, the only
// evidence available was the absence of whatever it was supposed to do next - so the question "is
// it blocked, and on what" was answered by adding a print somewhere and rebuilding, once per
// hypothesis. That is the cost this exists to remove: one call says which threads are parked, on
// which object's koid, in which process, and which core's queue they left.
//
// The waiters are registered by koid rather than by thread, so this walks the buckets the wake path
// itself uses - if a thread is here, a `wake_object` for that koid would reach it, and if it is not
// here, no wake ever will. That distinction is the whole diagnostic value.
//
// Locks are taken one bucket at a time and released before printing, because the serial write is
// slow and a bucket lock is on the wake path.
//
// AND EACH PROCESS IS NAMED, not only numbered (2026-11-09). A koid says which process; nothing in
// a log that stopped early says which koid was which, so a dump taken where it is needed most - a
// boot whose chain never spoke - was a list of numbers to be matched against a run that had not
// printed them. The name is copied under the bucket lock with a TRIED lock of its own: the name's
// lock is taken elsewhere around serial output, and waiting for it here would be one more lock
// order for a wake to deadlock against. A name that is busy is printed as `?`.
//
// IN BOTH BUILDS. It was `cfg(not(test))` while its one caller was the panic handler the test build
// replaces; `supervise` calls it now, and the test kernel runs `supervise`.
pub fn dump_blocked(reason: &str) {
	BLOCKED_DUMPS.fetch_add(1, Ordering::Relaxed);
	crate::serial_println!("sched: blocked threads ({reason}):");
	let mut total = 0usize;
	// ALLOC-OK: a diagnostic - a test, a debug path, a panic, or a boot that never reached its shell.
	let mut waits: Vec<(u64, u64, u64, ProcessLabel, ThreadState)> = Vec::new();
	for bucket in WAIT_BUCKETS.iter() {
		// Copied out under the lock, printed after it: a serial write with a wake-path lock held
		// would be a stall every core could see.
		// ALLOC-OK: a diagnostic - a test, a debug path, a panic, or a boot that never reached its shell.
		let entries: Vec<(u64, u64, u64, ProcessLabel, ThreadState)> = bucket.lock().iter().map(|w| (w.thread.header().koid(), w.koid, w.thread.process().header().koid(), ProcessLabel::of(&w.thread), w.thread.state())).collect();
		// ALLOC-OK: as above, and outside the bucket's lock.
		waits.extend(entries);
	}
	// ONE LINE A THREAD, every koid it waits on in it (2026-11-12). A line a koid was 210 lines on an x86_64 boot
	// stopped short of its shell - one thread alone waits on some seventy - and once a driver holds the console's UART
	// the kernel's output reaches the wire through a 16 KiB ring the driver empties: printed in one go, the list
	// overran it, and the end of the list and everything after it was dropped. A thread a line is a third of that.
	waits.sort_unstable_by_key(|wait| wait.0);
	for group in waits.chunk_by(|a, b| a.0 == b.0) {
		let (thread, _, process, label, state) = &group[0];
		// ALLOC-OK: as above.
		let mut koids = alloc::string::String::new();
		for (at, wait) in group.iter().enumerate() {
			let _ = core::fmt::Write::write_fmt(&mut koids, format_args!("{}{}", if at == 0 { "" } else { ", " }, wait.1));
		}
		crate::serial_println!("sched:   thread {thread} of process {process} ({}) waits on {} {koids} ({state:?})", label.as_str(), if group.len() == 1 { "koid" } else { "koids" });
		total += 1;
	}
	// The timed list is the other place a thread can be parked, and a thread in BOTH is waiting for
	// whichever comes first - so it is named twice on purpose rather than deduplicated into a
	// half-truth.
	// ALLOC-OK: as above.
	let timed: Vec<(u64, u64, ProcessLabel, u64, bool)> = TIMED_WAITERS.lock().iter().map(|w| (w.thread.header().koid(), w.thread.process().header().koid(), ProcessLabel::of(&w.thread), w.deadline, w.periodic)).collect();
	for (thread, process, label, deadline, periodic) in timed {
		crate::serial_println!("sched:   thread {thread} of process {process} ({}) waits until tick {deadline}{}", label.as_str(), if periodic { " (periodic)" } else { "" });
		total += 1;
	}
	if total == 0 {
		crate::serial_println!("sched:   none");
	}
}

// WHAT EVERY CORE IS DOING, beside what every parked thread waits on (2026-11-12): the thread each core runs and the
// threads queued behind it. A thread made runnable on a core that never ran it is in no wait bucket and on no timed
// list, so `dump_blocked` cannot name it - and it is the thread a lost wake leaves behind.
//
// NOTHING IS ALLOCATED UNDER A CORE'S SCHEDULER LOCK - `RunQueue` says why that lock may not ask the heap for
// anything - so the queue is copied into a fixed table and its length says how many did not fit; the walk holds
// clones of threads the queue itself keeps alive, so none is freed under the lock either. And the lock is TRIED, a
// bounded number of times: a core that holds its own for good is itself the answer, and the dump says so rather than
// joining it.
pub fn dump_cores(reason: &str) {
	const SHOWN: usize = 8;
	crate::serial_println!("sched: cores ({reason}), at tick {}:", arch::apic::ticks());
	for cpu in 0..crate::smp::cpu_count() {
		let slot = cpu_sched(cpu);
		let mut held = None;
		for _ in 0..100_000 {
			held = slot.inner.try_lock();
			if held.is_some() {
				break;
			}
			core::hint::spin_loop();
		}
		let Some(inner) = held else {
			crate::serial_println!("sched:   cpu {cpu}: its scheduler lock stayed held - nothing read");
			continue;
		};
		let running = inner.current.as_ref().map(|thread| (thread.header().koid(), thread.process().header().koid(), ProcessLabel::of(thread), thread.run_record(), thread.tick_record()));
		let length = inner.run_queue.len;
		let mut queued: [Option<Queued>; SHOWN] = [const { None }; SHOWN];
		let mut next = inner.run_queue.head.clone();
		// Bounded by the queue's own count, so a link that went wrong cannot keep this core here.
		for entry in 0..length {
			let Some(thread) = next else { break };
			if let Some(place) = queued.get_mut(entry) {
				// WHERE IT RESUMES, read while this core's lock keeps it off every core: a queued thread's saved stack
				// pointer is published before it is queued, and zero only for one still on its way out of a core.
				let saved = thread.kstack_ptr_load();
				let resumes = (saved != 0).then(|| arch::context::resume_point(saved));
				let (runs, last) = thread.run_record();
				*place = Some(Queued { koid: thread.header().koid(), process: thread.process().header().koid(), label: ProcessLabel::of(&thread), ran: RunRecord(runs, last), resumes, ticks: thread.tick_record(), thread: thread.clone() });
			}
			next = thread.run_link().clone();
		}
		drop(next);
		drop(inner);
		// AND WHAT THIS CORE WAS ASKED: a loop of system calls that return at once is told from a loop in a program's own
		// code by the count, and the number says which call (see `note_syscall`). Said only by a core that dispatched
		// any: a machine with a hundred cores lists a hundred, and the console's ring is what a long list overruns.
		let calls = SyscallsSeen(syscalls_on(cpu));
		match running {
			Some((thread, process, label, (runs, last), ticks)) => {
				crate::serial_println!("sched:   cpu {cpu} runs thread {thread} of process {process} ({}) - switched to {runs} time(s), last at tick {last}; {length} queued{calls}", label.as_str());
				crate::serial_println!("sched:       {}", TicksSeen(ticks));
			}
			None => crate::serial_println!("sched:   cpu {cpu} runs no thread; {length} queued{calls}"),
		}
		for Queued { koid: thread, process, label, ran, resumes, ticks, thread: handle } in queued.iter().flatten() {
			// NEVER RAN AND RAN-AND-GOT-NOWHERE, told apart: a thread queued for a whole window is either.
			match resumes {
				Some(at) if *at == arch::context::trampoline_address() => crate::serial_println!("sched:     queued: thread {thread} of process {process} ({}) - {ran}, resumes at {at:#x} (its first instruction)", label.as_str()),
				Some(at) => crate::serial_println!("sched:     queued: thread {thread} of process {process} ({}) - {ran}, resumes at {at:#x}", label.as_str()),
				None => crate::serial_println!("sched:     queued: thread {thread} of process {process} ({}) - {ran}, not parked yet", label.as_str()),
			}
			// AND WHERE IT WENT ROUND: where the ticks found it, and - for one the tick took off this core, whose stack
			// is still as the tick left it - the calls it was inside (`callers_of`).
			crate::serial_println!("sched:       {}", TicksSeen(*ticks));
			if ticks.preempted {
				let mut callers = [0u64; 16];
				let found = callers_of(handle, ticks, &mut callers);
				crate::serial_println!("sched:       {}", Callers(&callers[..found], ticks.user));
			}
		}
		if length > SHOWN {
			crate::serial_println!("sched:     and {} more", length - SHOWN);
		}
	}
}

// A queued thread as `dump_cores` copies it under its core's lock - the handle a clone of the queue's own, so nothing
// is freed under that lock, kept to read the thread's stack once the lock is dropped.
struct Queued {
	koid: u64,
	process: u64,
	label: ProcessLabel,
	ran: RunRecord,
	resumes: Option<u64>,
	ticks: TickRecord,
	thread: Arc<Thread>,
}

// Where the ticks found a listed thread, said as a reader needs it: the latest with its link register and stack
// pointer, and the instructions the three before it interrupted.
struct TicksSeen(TickRecord);

impl core::fmt::Display for TicksSeen {
	fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		let record = &self.0;
		if record.count == 0 {
			return write!(out, "no tick found it running");
		}
		write!(out, "{} tick(s) found it running; the last in {} at {:#x}", record.count, if record.user { "userspace" } else { "the kernel" }, record.at[0])?;
		if record.link != 0 {
			write!(out, ", link {:#x}", record.link)?;
		}
		write!(out, ", stack {:#x}", record.sp)?;
		let shown = record.count.min(4) as usize;
		for (back, at) in record.at[1..shown].iter().enumerate() {
			write!(out, "{}{at:#x}", if back == 0 { "; the ones before at " } else { ", " })?;
		}
		Ok(())
	}
}

// The system calls a core dispatched and the last one's number (`syscalls_on`), said only when there were any.
struct SyscallsSeen((u64, u64));

impl core::fmt::Display for SyscallsSeen {
	fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self.0 {
			(0, _) => Ok(()),
			(calls, last) => write!(out, "; {calls} system call(s) dispatched here, the last number {last}"),
		}
	}
}

// The code addresses `callers_of` found, said as a reader needs them.
struct Callers<'a>(&'a [u64], bool);

impl core::fmt::Display for Callers<'_> {
	fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		let stack = if self.1 { "user" } else { "kernel" };
		if self.0.is_empty() {
			return write!(out, "no code address on its {stack} stack above that point");
		}
		write!(out, "code addresses on its {stack} stack above that point, nearest first:")?;
		for (at, address) in self.0.iter().enumerate() {
			write!(out, "{}{address:#x}", if at == 0 { " " } else { ", " })?;
		}
		Ok(())
	}
}

// THE CALLS A THREAD WAS INSIDE when the tick that took it off its core interrupted it: the code addresses on its stack
// above the stack pointer the tick found, nearest first - return addresses, as a rule (2026-11-15). This kernel keeps
// no frame pointers, so the stack is read rather than walked, and a word is listed when it is code: on a kernel stack,
// an address in the kernel's text; on a user stack, one that lands on a page userspace may read and not write. Nothing
// is read unless the record says the latest tick is what took the thread off its core and no core has switched to it
// since, which is when the stack above that point still holds what the tick interrupted. Answers how many it found.
pub fn callers_of(thread: &Thread, record: &TickRecord, out: &mut [u64]) -> usize {
	if !record.preempted || record.sp % 8 != 0 {
		return 0;
	}
	if record.user { user_callers(thread, record.sp, out) } else { kernel_callers(thread, record.sp, out) }
}

// How far above the interrupted stack pointer `callers_of` reads: an unoptimised build's frames are deep - a volatile
// read alone was five calls in a development SystemManager - and the list should still reach the code that looped.
const CALLERS_SCAN_BYTES: u64 = 2048;

// A kernel stack is the thread's own, mapped for as long as the thread lives, and read in place - within its bounds.
fn kernel_callers(thread: &Thread, sp: u64, out: &mut [u64]) -> usize {
	unsafe extern "C" {
		// The first byte of the kernel's code and the byte after its last (the linker scripts).
		static __kernel_image_start: u8;
		static __kernel_text_end: u8;
	}
	let text = (&raw const __kernel_image_start as u64)..(&raw const __kernel_text_end as u64);
	let (base, bytes) = thread.kstack_region();
	let top = base + bytes as u64;
	if sp < base || sp >= top {
		return 0;
	}
	let mut found = 0;
	let mut at = sp;
	while at < top && at - sp < CALLERS_SCAN_BYTES && found < out.len() {
		// SAFETY: inside the thread's own kernel stack, which the caller's handle keeps mapped.
		let word = unsafe { (at as *const u64).read_volatile() };
		if text.contains(&word) {
			out[found] = word;
			found += 1;
		}
		at += 8;
	}
	found
}

// A user stack is the thread's process's, so it is read in that address space - which this core takes on for the copy
// alone, with interrupts off so nothing runs in it meanwhile, and gives back - through the faultable copy every system
// call uses: a page that is not there ends the read, not the dump.
fn user_callers(thread: &Thread, sp: u64, out: &mut [u64]) -> usize {
	const WORDS: usize = (CALLERS_SCAN_BYTES / 8) as usize;
	let end = crate::memlayout::USER_VA_END;
	if sp >= end {
		return 0;
	}
	let mut words = [0u64; WORDS];
	let len = (end - sp).min(CALLERS_SCAN_BYTES) as usize;
	let resume_if = arch::interrupts_enabled();
	arch::disable_interrupts();
	let previous = arch::context::read_cr3();
	switch_address_space(thread.address_space().cr3());
	// SAFETY: `words` is a kernel buffer of `len` bytes or more; the user address is the copy's to be wrong about.
	let read = arch::paging::user_access(|| unsafe { arch::usercopy::copy_from_user(words.as_mut_ptr().cast::<u8>(), sp, len) });
	let mut found = 0;
	for &word in &words[..read / 8] {
		if found == out.len() {
			break;
		}
		// Asked while the thread's address space is the one this core translates through.
		if word < end && arch::paging::translate_flags(word).is_some_and(|flags| flags & arch::paging::USER != 0 && flags & arch::paging::WRITABLE == 0) {
			out[found] = word;
			found += 1;
		}
	}
	switch_address_space(previous);
	restore_interrupts(resume_if);
	found
}

// THE SYSTEM CALLS EACH CORE DISPATCHED, and the number of the last (2026-11-15), for the list of a boot that stopped: a
// thread going round system calls that return at once - a wait that never waits - is told from one going round its
// own code by this count, and the number names the call. A slot a core to itself, a cache line each, so the dispatch
// path's two stores never contend.
#[repr(align(64))]
struct CoreCalls {
	count: AtomicU64,
	last: AtomicU64,
}

static CORE_CALLS: [CoreCalls; crate::smp::MAX_CPUS] = [const { CoreCalls { count: AtomicU64::new(0), last: AtomicU64::new(0) } }; crate::smp::MAX_CPUS];

// A system call numbered `number` is being dispatched on this core.
pub fn note_syscall(number: u64) {
	if let Some(calls) = CORE_CALLS.get(current_cpu_id()) {
		calls.count.store(calls.count.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
		calls.last.store(number, Ordering::Relaxed);
	}
}

// How many system calls core `cpu` dispatched, and the number of the last.
pub fn syscalls_on(cpu: usize) -> (u64, u64) {
	CORE_CALLS.get(cpu).map_or((0, 0), |calls| (calls.count.load(Ordering::Relaxed), calls.last.load(Ordering::Relaxed)))
}

// How a listed thread has run, said as a reader needs it: never, or how often and when last.
struct RunRecord(u64, u64);

impl core::fmt::Display for RunRecord {
	fn fmt(&self, out: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
		match self.0 {
			0 => write!(out, "never ran"),
			runs => write!(out, "switched to {runs} time(s), last at tick {}", self.1),
		}
	}
}

// THE THREADS NO LIST NAMES: created and never started. A process's first thread is made suspended and started as a
// separate step (`thread_create_suspended`, `thread_start`), and until it is started it is on no run queue and in no
// wait - so the cores' list and the parked threads' list both pass over it, and a boot whose next process was made
// but never let run would show nothing at all beside the process that made it. Every Domain from the root down is
// walked in fixed batches, nothing allocated. Answers how many it named.
pub fn dump_unstarted(reason: &str) -> usize {
	const SHOWN: usize = 16;
	crate::serial_println!("sched: threads created and never started ({reason}):");
	let mut named = 0;
	unstarted_in(&root_domain(), 0, &mut |thread, process, label| {
		if named < SHOWN {
			crate::serial_println!("sched:   thread {thread} of process {process} ({})", label.as_str());
		}
		named += 1;
	});
	match named {
		0 => crate::serial_println!("sched:   none"),
		named if named > SHOWN => crate::serial_println!("sched:   and {} more", named - SHOWN),
		_ => {}
	}
	named
}

// The koids of every thread created and never started, into `out`; how many there were (more than `out` holds is
// counted, not written). The walk `dump_unstarted` prints, for the test that asks what it finds.
#[cfg(test)]
pub fn unstarted_threads(out: &mut [u64]) -> usize {
	let mut count = 0;
	unstarted_in(&root_domain(), 0, &mut |thread, _, _| {
		if let Some(slot) = out.get_mut(count) {
			*slot = thread;
		}
		count += 1;
	});
	count
}

// The threads of every process under `domain` that were created and never started.
fn unstarted_in(domain: &Arc<Domain>, depth: usize, found: &mut dyn FnMut(u64, u64, &ProcessLabel)) {
	each_process(domain, depth, &mut |_, process| {
		let mut from = 0;
		loop {
			let mut threads: [Option<Arc<Thread>>; 8] = [const { None }; 8];
			let (count, after) = process.live_threads_from(from, &mut threads);
			for thread in threads.iter().flatten() {
				if !thread.is_started() {
					found(thread.header().koid(), process.header().koid(), &ProcessLabel::of(thread));
				}
			}
			if count == 0 && after == from {
				break;
			}
			from = after;
		}
	});
}

// One Domain's processes and then its children's, to a bounded depth - a Domain tree deeper than any this system
// builds is cut there rather than followed. Walked in fixed batches, nothing allocated.
fn each_process(domain: &Arc<Domain>, depth: usize, found: &mut dyn FnMut(&Arc<Domain>, &Arc<Process>)) {
	const DEEPEST: usize = 8;
	let mut at = 0;
	loop {
		let mut batch: [Option<Arc<Process>>; 8] = [const { None }; 8];
		let (written, next) = domain.processes_from(at, &mut batch);
		for process in batch.iter().flatten() {
			found(domain, process);
		}
		if written == 0 && next == at {
			break;
		}
		at = next;
	}
	if depth >= DEEPEST {
		return;
	}
	let mut at = 0;
	loop {
		let mut children: [Option<Arc<Domain>>; 8] = [const { None }; 8];
		let (written, next) = domain.children_from(at, &mut children);
		for child in children.iter().flatten() {
			each_process(child, depth + 1, found);
		}
		if written == 0 && next == at {
			break;
		}
		at = next;
	}
}

// EVERY PROCESS BY ITS DOMAIN, WITH HOW MANY THREADS IT HAS (2026-11-15). A process is made, loaded and given its first
// thread as separate steps, and one stopped between them has no thread for any other list to name: the sixth aarch64
// stall's SystemManager may have made ServiceManager's Domain and process and not got as far as its thread, and nothing
// said whether it had. Printed after the parked threads, because a boot further on has many processes and the
// console's ring keeps the head of a burst - so what a long list loses is this list's tail. Answers how many it named.
pub fn dump_processes(reason: &str) -> usize {
	const SHOWN: usize = 32;
	crate::serial_println!("sched: processes by Domain ({reason}):");
	let mut named = 0;
	each_process(&root_domain(), 0, &mut |domain, process| {
		if named < SHOWN {
			let label = ProcessLabel::of_process(process);
			crate::serial_println!("sched:   Domain {}: process {} ({}) - {} thread(s){}", domain.header().koid(), process.header().koid(), label.as_str(), process.live_thread_count(), if process.is_terminated() { ", terminated" } else { "" });
		}
		named += 1;
	});
	match named {
		0 => crate::serial_println!("sched:   none"),
		named if named > SHOWN => crate::serial_println!("sched:   and {} more", named - SHOWN),
		_ => {}
	}
	named
}

// How many threads the walk `dump_processes` prints for the process `koid` - None when the walk does not reach it.
#[cfg(test)]
pub fn process_listed(koid: u64) -> Option<usize> {
	let mut threads = None;
	each_process(&root_domain(), 0, &mut |_, process| {
		if process.header().koid() == koid {
			threads = Some(process.live_thread_count());
		}
	});
	threads
}

// How many times `dump_blocked` has run. Read by the test that asks whether a boot window that
// heard nothing from its chain says what the chain is waiting on.
static BLOCKED_DUMPS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub fn blocked_dumps() -> u64 {
	BLOCKED_DUMPS.load(Ordering::Relaxed)
}

// A process's label, copied by value so it can leave the lock it was read under.
struct ProcessLabel {
	bytes: [u8; 32],
	len: usize,
	busy: bool,
}

impl ProcessLabel {
	fn of(thread: &Thread) -> Self {
		Self::of_process(thread.process())
	}

	fn of_process(process: &Process) -> Self {
		let mut bytes = [0u8; 32];
		match process.header().try_copy_name(&mut bytes) {
			Some(len) => Self { bytes, len, busy: false },
			None => Self { bytes, len: 0, busy: true },
		}
	}

	fn as_str(&self) -> &str {
		if self.busy {
			return "?";
		}
		if self.len == 0 {
			return "unnamed";
		}
		// A label cut at the buffer's end can end inside a character; what came before it is kept.
		let bytes = &self.bytes[..self.len];
		match core::str::from_utf8(bytes) {
			Ok(text) => text,
			Err(error) => core::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or("?"),
		}
	}
}

// Register the idle hook the BSP runs while spinning for the next deadline.
// Called from the panic handler, which the test build replaces with its own.
#[cfg(not(test))]
pub fn set_idle_hook(hook: fn()) {
	IDLE_HOOK.store(hook as usize as u64, Ordering::Release);
}

// WHETHER THIS CORE HAS A THREAD TO RUN - the last check every halt makes with interrupts masked.
pub fn runnable() -> bool {
	!cpu_sched(current_cpu_id()).inner.lock().run_queue.is_empty()
}

// The idle hook, for the boot processor's console loop: it runs on every wake of that loop, so what the
// hook polls - the housekeeping among it - runs at the bound that woke it.
#[cfg(not(test))]
pub fn run_idle_hook_now() {
	run_idle_hook();
}

// Run the registered idle hook, if any.
fn run_idle_hook() {
	let raw = IDLE_HOOK.load(Ordering::Acquire);
	if raw != 0 {
		let hook: fn() = unsafe { core::mem::transmute::<usize, fn()>(raw as usize) };
		hook();
	}
}

// Run ready threads on the current core until the run queue drains or the given ABSOLUTE TICK
// DEADLINE passes, then return. Answers false when the deadline cut it short.
//
// Used by the bootstrap context to drive cooperative kernel threads to completion.
// If the queue drains while threads are blocked with a deadline, spin until the
// nearest PROGRESS deadline and wake them, so a timed wait completes; threads
// blocked with no deadline (waiting on an object nothing will signal here) or with
// only a PERIODIC deadline (a housekeeping tick, WAIT_PERIODIC) are left parked
// and this returns - the caller's standing loop re-enters, and each entry's
// check_deadlines wakes whatever housekeeping came due.
//
// THE UNBOUNDED WRAPPER IS NOW TEST-ONLY (2026-09-02). `run_until_idle()` is this with
// `NO_DEADLINE`, and its last PRODUCTION caller was the console loop - whose housekeeping, the IOMMU
// fault drain among it, was therefore unreachable on any machine with continuously runnable work.
// A test drives a fixed amount of cooperative work to completion and wants exactly that, so the
// wrapper stays for them and is compiled only into their build; production callers name the bound
// they are running under.
//
// IT HAS TO BE RESPECTED IN BOTH HALVES OF THIS FUNCTION, and that is the whole reason it exists.
// Capping the wait alone is not enough: the body is `while !run_queue.is_empty() { reschedule }` and
// only THEN a bounded wait, so a thread that yields and requeues itself keeps the queue non-empty
// and the drain never reaches the part where a deadline is consulted. A caller that thought it had
// bounded this by passing a deadline to the wait would have bounded nothing against exactly the
// workload a boot that is failing to settle produces.
//
// So: the drain checks the deadline BETWEEN reschedules, and the wait sleeps until whichever comes
// first of the nearest progress deadline and this one.
#[cfg(test)]
pub fn run_until_idle() {
	run_until_idle_until(NO_DEADLINE);
}

pub fn run_until_idle_until(outer: u64) -> bool {
	let cpu = current_cpu_id();
	// PUBLISHED, so the switch path can read it. See `CpuSched::drain_deadline` for why a local
	// would not be enough - and for the test that proved it.
	//
	// The previous value is restored rather than cleared: a bounded drain nested inside another must
	// not hand the outer one an unbounded window on its way out.
	let previous = cpu_sched(cpu).drain_deadline.swap(outer, Ordering::AcqRel);
	let result = run_until_idle_bounded(cpu, outer);
	cpu_sched(cpu).drain_deadline.store(previous, Ordering::Release);
	result
}

fn run_until_idle_bounded(cpu: usize, outer: u64) -> bool {
	let expired = |outer: u64| outer != NO_DEADLINE && arch::apic::ticks() >= outer;
	loop {
		while !cpu_sched(cpu).inner.lock().run_queue.is_empty() {
			if expired(outer) {
				// A BUSY BOOT CORE STILL OWES THE MACHINE ITS TIMEOUTS. This drain is the only place a
				// deadline is scanned, and the scans below are reached when the queue empties - which on
				// a core that a stream of device wakes keeps busy may be never. Every caller comes back
				// within a tick, so scanning at each window's end bounds a timeout's lateness by one.
				check_deadlines();
				reap(cpu_sched(cpu));
				return false;
			}
			// A REQUEST THAT WAITS FOR THE BOOT CORE'S IDLE CONTEXT is run here, between two threads' turns, and not only
			// at a halt: a machine with a thread that never blocks does not settle - see `reschedule_as`.
			if cpu == 0 && arch::sleep::s3_pending() {
				arch::sleep::run_pending();
				continue;
			}
			// INJECTED IDLE on this core, with the deadlines still checked at each wake.
			if let Some(until) = injecting(cpu) {
				crate::idle::halt(Some(until), || false);
				check_deadlines();
				continue;
			}
			reschedule(Disposition::Requeue);
		}
		// Wake anything already past its deadline - a periodic wait does not count as
		// progress below, but it must still run when due.
		check_deadlines();
		if !cpu_sched(cpu).inner.lock().run_queue.is_empty() {
			continue;
		}
		if expired(outer) {
			reap(cpu_sched(cpu));
			return false;
		}
		match min_deadline() {
			Some(deadline) => {
				// WHICHEVER COMES FIRST. A wait that slept to the nearest progress deadline would
				// overshoot the caller's window by however far away that deadline happened to be.
				let deadline = if outer == NO_DEADLINE { deadline } else { core::cmp::min(deadline, outer) };
				// Wait for the nearest deadline by HALTING between checks, not busy-spinning.
				// A spinning BSP pegs a host core at 100% AND - because the idle hook polls
				// the serial UART (an `inb` on the LSR) every pass - floods KVM with port-I/O
				// VM-exits that each grab the QEMU big lock, starving the device-emulation /
				// display-encode thread and making the framebuffer console feel laggy. Halting
				// yields the vCPU; the halt's one-shot (the window's end, or the earliest
				// deadline of any kind) and any device IRQ or wake IPI end it to re-check the
				// run queue, so an IRQ-woken driver (e.g. a virtio RX completion) still runs
				// promptly. The run-queue check drops its lock each pass so the ISR that
				// enqueues the woken thread can run between checks, the idle hook runs each
				// wake so the BSP keeps draining serial TX and polling serial input, and
				// check_deadlines runs each wake so a periodic wait due inside this window
				// still wakes on time.
				while arch::apic::ticks() < deadline && cpu_sched(cpu).inner.lock().run_queue.is_empty() {
					// ANSWER TLB SHOOTDOWNS HERE TOO, for the reason `cpu_idle_loop` gives and this
					// loop did not: a core that requested a shootdown waits for every other core to
					// acknowledge, and this one is sitting in a deadline wait. Relying on the wake
					// IPI's handler is not enough - `mem::tlb::shootdown` says so in its own comment,
					// and names the test that proved it - so the requester spun its two-hundred-
					// million-spin timeout per collision while the BSP halted here without ever
					// looking at its flag.
					//
					// That is an SMP-only deadlock, which is exactly what the evidence said: on
					// `--smp 1` the whole path completes, because `shootdown` returns immediately
					// when there is one core; on eight it hung, differently each run, wherever the
					// collision happened to land. `cpu_idle_loop` has serviced pending requests in
					// its own loop since that fix; this loop is the one that was missed.
					crate::mem::tlb::service_pending();
					run_idle_hook();
					arch::serial::drain_tx();
					check_deadlines();
					// A ONE-SHOT FOR THE WINDOW'S END - or earlier, for a deadline, the housekeeping bound or
					// held output - with the run queue checked under the mask, so a thread an interrupt or
					// `check_deadlines` made runnable in the gap ends the halt at once.
					crate::idle::halt(Some(deadline), || !cpu_sched(cpu).inner.lock().run_queue.is_empty());
				}
				check_deadlines();
			}
			// Nothing runnable and nothing waiting: idle, whatever the caller's window says.
			None => break,
		}
	}
	reap(cpu_sched(cpu));
	true
}

// Idle loop for application processors: run any ready thread, otherwise HALT until
// the next interrupt and re-check. An idle core yields its physical CPU instead of
// busy-spinning - which, under virtualization, would steal host time from the cores
// doing real work and from the host's own device emulation - and takes no periodic
// tick while it halts: work another core enqueues onto this core's run queue (rare -
// wakeups land on the waker's core, not here) comes with a wake IPI (`enqueue_on`).
//
// APs deliberately do NOT drive the wait registry's DEADLINES: expiry is checked by
// `check_deadlines`, which only the BSP's bounded drain (`run_until_idle_until`) runs, so a
// timed-out waiter is always woken by the BSP. That is a statement about timeouts, not about
// wakes in general - `wake_object` runs on whichever core signals the object and enqueues the
// waiter THERE, which is the wake-side migration described at the top of this file. Per-core
// deadline expiry is still a refinement, and the timer tick preempts without consulting it.
pub fn cpu_idle_loop() -> ! {
	loop {
		// INJECTED IDLE: halted until it ends, whatever is runnable.
		while let Some(until) = injecting(current_cpu_id()) {
			crate::idle::halt(Some(until), || false);
		}
		reschedule(Disposition::Requeue);
		// A THREAD THAT EXITED HERE IS DROPPED NOW, not at this core's next reschedule: that used to be at
		// most a tick away, and an idle core with no tick may not reschedule again for a long time - holding
		// the dead thread, and its Domain's charge, all that while. This is the idle context, so the dead
		// thread's stack is no longer in use.
		reap(cpu_sched(current_cpu_id()));
		// Answer any TLB shootdown before settling. The interrupt handlers service these
		// too; this is the path for a core that was already awake and looping, and on
		// RISC-V it is the only one - its wake IPI has no handler of its own.
		crate::mem::tlb::service_pending();
		// An idle core has nothing better to do than push the serial ring to the wire.
		arch::serial::drain_tx();
		// Lost-wakeup-safe idle: `idle::halt` masks interrupts, re-checks the run queue under the
		// mask, and only waits if it is still empty - entered masked, so a wake event (a cross-core
		// IPI, the timer) that arrives after the check is held pending and ends the wait rather than
		// being consumed in the gap before it. AND WITHOUT A TICK: this core's timer is a one-shot for
		// nothing at all unless held output caps it, because work placed here comes with a wake IPI
		// and deadlines are the boot processor's.
		crate::idle::halt(None, || !cpu_sched(current_cpu_id()).inner.lock().run_queue.is_empty());
	}
}

// Drop a thread that exited on this core. Runs in the context switched to after
// the exit, so the dead thread's stack is guaranteed no longer in use.
fn reap(sched: &CpuSched) {
	let dead = sched.inner.lock().zombie.take();
	drop(dead);
}

// WHERE A TICK INTERRUPTED THE THREAD IT FOUND, as each port's timer entry reads it off its trap frame: the instruction,
// the link register (aarch64's x30, riscv64's ra; x86_64 has none and says zero), and the stack pointer it was
// interrupted at - the user stack's for a thread in userspace, the kernel stack's for one in the kernel.
#[derive(Clone, Copy)]
pub struct Interrupted {
	pub pc: u64,
	pub link: u64,
	pub sp: u64,
}

// Preempt the running thread when its time slice expires, rotating to the next
// ready thread on this core. Called from the timer ISR (interrupts disabled, EOI
// already sent). A no-op in the idle context (no current thread) or when no other
// thread is ready, so a sole thread keeps running uninterrupted and the idle loop
// is never disturbed. The quantum is one timer tick (10 ms): a fair per-core round
// robin. Ring-0 and ring-3 threads alike reach here - a ring-3 interrupt frame
// lands on the thread's own kernel stack (per-thread TSS.RSP0), so the preemptive
// switch travels with the thread either way. `from_user` is true when the timer
// interrupted ring 3: user code holds no kernel locks, so a thread whose process
// was killed while it spun in ring 3 is retired right here - the one kill point a
// never-syscalling loop cannot dodge.
pub fn on_timer_preempt(from_user: bool, at: Interrupted) {
	// EVERY CORE ANSWERS A SHOOTDOWN ON ITS OWN TICK, whatever it is running.
	//
	// The wake IPI was the only thing that could make a BUSY core look, and `mem::tlb` already says
	// in as many words why that is not enough: "the wake IPI is serviced by the handler only when
	// the core takes it, and a core that masks interrupts for a lock, or is already inside this
	// function, does not." That argument was applied to the requester's wait and not to the target.
	//
	// MEASURED, not assumed. On aarch64 at 8 cores the shootdown timed out at 6/7 every time, and
	// the six that answered were the six sitting in `cpu_idle_loop` - which services on its own. The
	// instrumentation added for this says it plainly: `cpu 1 is at generation 1 and was asked for 2;
	// it has serviced 19 time(s) since boot` while the requester had looked 200,000,576 times. A
	// core running a thread never looked at all.
	//
	// The cost is one relaxed load per tick per core, and it bounds a shootdown by one tick on any
	// core that is running anything - which is the case the IPI was supposed to cover. It is not a
	// claim that the IPI works: it removes the dependency on the IPI being the only thing that can.
	//
	// AFTER the preemption gate, and that placement was learned rather than chosen. It went before it
	// first, on the reasoning that a shootdown is owed by every core whether or not this one is
	// preemptible yet - and x86_64 died on the first tick of the boot with a null dereference in
	// `percpu::this_cpu`. That flag is not only a policy switch: nothing has published this core's
	// per-CPU block until it is set, and `service_pending` asks the block which core it is on.
	//
	// Nothing is lost by waiting. Before preemption is enabled there are no other cores running
	// threads, so there is no busy core holding a stale translation for this to reach.
	if !PREEMPTION_ENABLED.load(Ordering::Relaxed) {
		return;
	}
	crate::mem::tlb::service_pending();
	let sched = cpu_sched(current_cpu_id());
	// WHERE THIS TICK FOUND THE THREAD, for the list of a boot that stopped (see `Thread::note_interrupted`).
	if let Some(thread) = sched.inner.lock().current.as_ref() {
		thread.note_interrupted(at.pc, at.link, at.sp, from_user);
	}
	if from_user {
		// No Arc is held across the never-returning Retire (the closure yields a
		// plain bool), and the lock guard drops at the end of the statement.
		let killed = sched.inner.lock().current.as_ref().is_some_and(|t| t.process().is_killed());
		if killed {
			// ACCOUNTED OUT FIRST, the way `exit` does it.
			//
			// This retired the thread directly and never called `thread_exited`, so a thread killed
			// here was never counted out: `Thread::drop` compensates only for a thread that never
			// STARTED, and this one had. The process's live-thread count then stayed permanently
			// high, "last thread exited" never became true, and its finaliser never ran - for every
			// process killed while spinning in ring 3, which is exactly the case this kill point
			// exists to catch.
			//
			// Scoped so the Arc is released before the retire: `reschedule(Retire)` does not return,
			// and holding it would pin the thread and keep its slot from being refunded.
			{
				if let Some(thread) = current_thread() {
					if thread.process().thread_exited() {
						thread.process().mark_exited();
					}
				}
			}
			reschedule(Disposition::Retire);
			// Retire switched away for good; this frame is never resumed.
			arch::halt_loop();
		}
		// SIG_STOP ENFORCED HERE TOO, for the same reason the kill is.
		//
		// Stop delivery set the flag and woke blocked threads, and the only places that consulted it
		// were the blocking wait paths - so a CPU-bound user loop, or one issuing nothing but
		// non-waiting syscalls, ran on after `SIG_STOP` for as long as it liked. This is the point a
		// never-syscalling loop cannot dodge, and `from_user` means it holds no kernel locks.
		//
		// Parked on the process's own koid, which is exactly what `SIG_CONT` wakes.
		// AND A FREEZE FOR A SLEEP, which parks here the same way on a flag of its own.
		let held = sched.inner.lock().current.as_ref().is_some_and(|t| t.process().is_held());
		if held {
			let parked = current_thread().map(|t| (t.process().clone(), t.process().header().koid()));
			if let Some((process, koid)) = parked {
				// The Arc is released before the park: `block_on_flagged` does not return until the
				// thread is woken, and holding it would pin the process for that whole time.
				let ready = {
					let process = process.clone();
					move || !process.is_held()
				};
				let frozen = process.is_frozen();
				drop(process);
				block_on_flagged(koid, NO_DEADLINE, false, ready);
				// A FROZEN THREAD DOES NOT GO BACK TO USER MODE ON A SPURIOUS WAKE: the freeze promised none would.
				if frozen {
					park_if_frozen();
				}
			}
			return;
		}
	}
	// A BUSY CORE'S TICK is one of the performance governor's points, and where the idle its thermal limit injects is
	// taken from.
	let cpu = current_cpu_id();
	let inject = crate::processor::on_tick(cpu) && {
		let ticks = crate::processor::take_injection(cpu);
		if ticks > 0 {
			INJECT_UNTIL[cpu].store(arch::apic::ticks().saturating_add(ticks), Ordering::Release);
		}
		ticks > 0
	};
	{
		let inner = sched.inner.lock();
		// A SOLE THREAD KEEPS ITS CORE - but not the boot core while a request waits for that core's idle context, which
		// a thread that never blocks would otherwise hold off for as long as it runs (see `reschedule_as`), and not a
		// core owing injected idle, or a bounded drain whose caller must regain this core after its deadline.
		let owed = cpu == 0 && arch::sleep::s3_pending();
		if inner.current.is_none() || (inner.run_queue.is_empty() && !owed && !inject && !sched.drain_expired()) {
			return;
		}
	}
	reschedule_as(Disposition::Requeue, perfbuf::LEFT_PREEMPTED);
}

// THE IDLE A CORE OWES ITS THERMAL LIMIT: until this tick it halts whatever is runnable. Zero: none.
static INJECT_UNTIL: [AtomicU64; crate::smp::MAX_CPUS] = [const { AtomicU64::new(0) }; crate::smp::MAX_CPUS];

// The tick core `cpu`'s injected idle ends at, while it is injecting.
pub fn injecting(cpu: usize) -> Option<u64> {
	let until = INJECT_UNTIL[cpu].load(Ordering::Acquire);
	(until != 0 && until > arch::apic::ticks()).then_some(until)
}

// Load `want_cr3` into CR3 unless it is already active. All kernel code and
// stacks live in the higher half, mapped identically in every address space, so
// switching the active address space mid-context-switch keeps the running code
// and both stacks mapped.
fn switch_address_space(want_cr3: u64) {
	if arch::context::read_cr3() != want_cr3 {
		// Refuse to load a CR3 whose kernel half has drifted from the kernel's own, because
		// the alternative is not an error - it is a triple fault. The very next instruction
		// fetch happens through these tables, so a missing kernel mapping faults at the
		// current instruction pointer, the handler needs that same mapping and faults again,
		// and the CPU resets with nothing on the wire. Panicking here names the address space
		// and the entry instead.
		let kernel_cr3 = KERNEL_CR3.load(Ordering::Acquire);
		if kernel_cr3 != 0
			&& want_cr3 != kernel_cr3
			&& let Some((index, theirs, ours)) = arch::paging::kernel_half_divergence(want_cr3, kernel_cr3)
		{
			panic!("address space {want_cr3:#x} diverges from the kernel mapping at PML4[{index}]: {theirs:#x} vs {ours:#x}");
		}
		unsafe { arch::context::write_cr3(want_cr3) };
	}
}

// Core scheduling step: pick the next ready thread and context-switch to it.
fn reschedule(disp: Disposition) {
	let why = match disp {
		Disposition::Requeue => perfbuf::LEFT_YIELDED,
		Disposition::Retire => perfbuf::LEFT_EXITED,
		Disposition::Block => perfbuf::LEFT_BLOCKED,
	};
	reschedule_as(disp, why);
}

// The same, with the reason the frame account records for the outgoing thread: a requeue is a YIELD
// unless the tick preempted it, which only `on_timer_preempt` knows.
fn reschedule_as(disp: Disposition, why: u8) {
	// The whole switch runs with interrupts disabled so the timer ISR cannot fire
	// between dropping the run-queue lock and completing switch_context (which would
	// corrupt the half-switched stack). The interrupt flag is not part of the saved
	// context, so capture it here and restore it when this thread is switched back
	// to. A ring-3 syscall runs with interrupts masked (FMASK); a thread preempted
	// by the timer captured resume_if = false and stays masked through the ISR tail,
	// after which iretq restores its real flag.
	let resume_if = arch::interrupts_enabled();
	arch::disable_interrupts();

	let sched = cpu_sched(current_cpu_id());
	reap(sched);

	let mut guard = sched.inner.lock();
	#[cfg(test)]
	observe_placed_execution(guard.current.as_deref());
	// THE DRAIN'S WINDOW ENDS A THREAD'S TURN, and this is the only place it can.
	//
	// Only for a REQUEUE: a thread that is blocking or retiring is leaving anyway, and both of those
	// paths already return to the idle context. This is the yielding thread, which would otherwise
	// be handed straight back its own turn for as long as it cares to take it.
	// AND SO DOES A REQUEST THAT WAITS FOR THE BOOT CORE'S IDLE CONTEXT - an S3, hibernation's snapshot, a restore's
	// replacement (`arch::sleep::run_pending`): a thread that never blocks would otherwise keep the boot core from ever
	// reaching it, and nothing freezes a service before a restore. The thread is requeued, and runs again once the
	// request has been answered.
	let boot_core_owed = current_cpu_id() == 0 && arch::sleep::s3_pending();
	// AND SO DOES THE IDLE THE PROCESSOR'S THERMAL LIMIT INJECTS (`processor::take_injection`): the thread is requeued
	// and the core halts until the injection ends.
	let injecting = injecting(current_cpu_id()).is_some();
	if matches!(disp, Disposition::Requeue) && guard.current.is_some() && (sched.drain_expired() || boot_core_owed || injecting) {
		let prev = guard.current.take().expect("checked on the line above");
		// THE TICK IS WHAT TOOK IT OFF THIS CORE, for the list of a boot that stopped (`Thread::note_preempted`).
		if why == perfbuf::LEFT_PREEMPTED {
			prev.note_preempted();
		}
		let old_sp = prev.kstack_ptr_addr();
		prev.set_state(ThreadState::Ready);
		if crate::perf::armed() {
			crate::perf::switch(Some(&prev), None, why);
		}
		// ALLOC-OK: the intrusive `RunQueue` moves pointers - the link lives in the `Thread`.
		guard.run_queue.push_back(prev);
		let new_sp = sched.idle_sp.load(Ordering::Acquire);
		drop(guard);
		// The idle context runs on this core's boot stack, which no Thread describes.
		arch::percpu::use_idle_stack();
		arch::ioports::switch_to_idle();
		check_switch_target("IDLE", new_sp);
		switch_address_space(KERNEL_CR3.load(Ordering::Acquire));
		unsafe { arch::context::switch_context(old_sp, new_sp) };
		restore_interrupts(resume_if);
		return;
	}
	let next = guard.run_queue.pop_front();
	let prev = guard.current.take();

	match next {
		Some(next) => {
			// THE FRAME ACCOUNT'S SWITCH RECORD, before the outgoing thread is stashed away.
			if crate::perf::armed() {
				crate::perf::switch(prev.as_deref(), Some(&next), why);
			}
			// As above: the tick is what took it off this core.
			if why == perfbuf::LEFT_PREEMPTED
				&& let Some(prev) = prev.as_ref()
			{
				prev.note_preempted();
			}
			let old_sp = stash_prev(&mut guard, sched, prev, disp);
			next.set_state(ThreadState::Running);
			// COUNTED, so a list of a boot that stopped can tell a thread that never ran from one that got nowhere.
			next.note_run(arch::apic::ticks());
			let new_sp = next.kstack_ptr_load();
			let new_cr3 = next.address_space().cr3();
			// Track the incoming thread's parked syscall stack on this core, so a
			// ring-3 syscall it issues after resuming lands on its own kernel stack
			// even though every thread this core runs shares the one per-CPU block.
			let new_syscall_rsp = next.syscall_rsp_load();
			// AND WHICH STACK THIS CORE IS ABOUT TO BE ON, so the exception entry can refuse to
			// save a trap frame anywhere else. Published here, with the rest of the incoming
			// thread's per-CPU state and with interrupts already disabled: an exception taken
			// between this and `switch_context` would judge the outgoing stack pointer against the
			// incoming thread's bounds, so the two cannot be separated.
			let new_stack = next.kstack_region();
			// AND WHICH PORTS ITS PROCESS MAY USE. The pointer stays valid while the thread is current,
			// and the thread holds its process alive.
			let new_process: *const crate::object::process::Process = Arc::as_ptr(next.process());
			guard.current = Some(next);
			drop(guard);
			arch::percpu::set_stack_bounds(new_stack.0, new_stack.1);
			// SAFETY: `new_process` is the incoming thread's own, and that thread is now `current`.
			arch::ioports::switch_in(unsafe { &*new_process });
			check_switch_target("THREAD", new_sp);
			arch::percpu::set_kernel_rsp(new_syscall_rsp);
			// Point TSS.RSP0 at the same parked position, so a ring-3 interrupt taken
			// while this thread runs lands on its own kernel stack (a zero value - a
			// thread that never entered ring 3 - leaves the slot alone; it cannot take
			// a ring-3 interrupt, and usermode::enter sets the slot itself).
			arch::percpu::set_rsp0(new_syscall_rsp);
			switch_address_space(new_cr3);
			unsafe { arch::context::switch_context(old_sp, new_sp) };
			// Resumed on this thread: restore the interrupt state it switched with.
			restore_interrupts(resume_if);
		}
		None => match prev {
			// Idle context with nothing to run: return to the idle loop.
			None => {
				drop(guard);
				restore_interrupts(resume_if);
			}
			Some(prev) => match disp {
				Disposition::Retire => {
					// Current thread exited and nothing else is ready: switch
					// back to this core's idle context on the kernel address
					// space, so reaping the dead thread frees its page tables
					// while off their own CR3.
					let old_sp = prev.kstack_ptr_addr();
					prev.set_state(ThreadState::Exited);
					if crate::perf::armed() {
						crate::perf::switch(Some(&prev), None, why);
					}
					guard.zombie = Some(prev);
					guard.current = None;
					let new_sp = sched.idle_sp.load(Ordering::Acquire);
					drop(guard);
					// The idle context runs on this core's boot stack, which no Thread describes -
					// so the exception entry's stack check is told it does not know, rather than
					// left judging against the bounds of a thread that has just exited.
					arch::percpu::use_idle_stack();
					arch::ioports::switch_to_idle();
					check_switch_target("IDLE", new_sp);
					switch_address_space(KERNEL_CR3.load(Ordering::Acquire));
					unsafe { arch::context::switch_context(old_sp, new_sp) };
				}
				Disposition::Requeue => {
					// Sole runnable thread yielded (or was preempted): keep running
					// it, no switch.
					prev.set_state(ThreadState::Running);
					guard.current = Some(prev);
					drop(guard);
					restore_interrupts(resume_if);
				}
				Disposition::Block => {
					// Blocked with nothing else ready: save our SP and switch to
					// this core's idle context on the kernel address space. The
					// wait registry keeps us alive; we resume right here when woken
					// and rescheduled onto a core.
					let old_sp = prev.kstack_ptr_addr();
					if crate::perf::armed() {
						crate::perf::switch(Some(&prev), None, why);
					}
					guard.current = None;
					let new_sp = sched.idle_sp.load(Ordering::Acquire);
					drop(guard);
					// Same as the retire path: the idle stack is not a thread's, so the check is
					// disabled rather than aimed at the blocked thread's stack.
					arch::percpu::use_idle_stack();
					arch::ioports::switch_to_idle();
					check_switch_target("IDLE", new_sp);
					switch_address_space(KERNEL_CR3.load(Ordering::Acquire));
					unsafe { arch::context::switch_context(old_sp, new_sp) };
					// Woken and resumed: restore the interrupt state we blocked with.
					restore_interrupts(resume_if);
				}
			},
		},
	}
}

// The stack pointer this core is about to switch ONTO, checked against the stack it is supposed to
// be on before the switch makes it the live one.
//
// One step earlier than the exception vectors, and that is the whole point. The vectors catch a bad
// `SP` when the next trap arrives, by which time the only thing left to say is that it is bad; this
// catches the moment a saved pointer is USED, which names the slot it came out of. Both are cheap
// and neither replaces the other.
//
// `(0, 0)` bounds mean the port records none, so there is nothing to check and the call costs a
// load and a branch.
fn check_switch_target(what: &str, new_sp: u64) {
	let (floor, span) = arch::percpu::stack_bounds();
	if span == 0 || new_sp.wrapping_sub(floor) <= span {
		return;
	}
	crate::serial_println!("sched: {what} STACK POINTER {new_sp:#x} IS NOT ON THE STACK IT BELONGS TO ({floor:#x}..={:#x}) - it was overwritten while parked, and switching onto it is what turns that into an unrecoverable trap", floor + span);
}

// Restore the interrupt flag captured at the start of a reschedule. Called after
// the run-queue guard has been dropped (the guard's own irq-safe drop leaves
// interrupts disabled, since reschedule disabled them up front).
fn restore_interrupts(resume_if: bool) {
	if resume_if {
		arch::enable_interrupts();
	} else {
		arch::disable_interrupts();
	}
}

// Move the outgoing thread into the run queue (yield) or the zombie slot (exit),
// and return the address its stack pointer must be saved to. For the idle context
// (no current thread) this is the per-CPU idle save slot.
fn stash_prev(inner: &mut CpuSchedInner, sched: &CpuSched, prev: Option<Arc<Thread>>, disp: Disposition) -> *mut u64 {
	match prev {
		None => sched.idle_sp.as_ptr(),
		Some(prev) => {
			let slot = prev.kstack_ptr_addr();
			match disp {
				Disposition::Retire => {
					prev.set_state(ThreadState::Exited);
					inner.zombie = Some(prev);
				}
				Disposition::Requeue => {
					prev.set_state(ThreadState::Ready);
					// ALLOC-OK: NOTHING IS ALLOCATED. The intrusive `RunQueue` above moves pointers - the link lives in the `Thread` - so this cannot allocate and cannot fail. The marker used to say "bounded by the Domain thread quota", which is the argument this file was rewritten to disprove: a bound is not a booking. The reason it is safe is the data structure, and saying so keeps the old argument from coming back.
					inner.run_queue.push_back(prev);
				}
				Disposition::Block => {
					// State is already Blocked; keep the thread off the run queue and
					// the zombie slot. The wait registry holds the Arc that keeps it
					// alive, so dropping this one is fine.
				}
			}
			slot
		}
	}
}

#[cfg(test)]
mod tests;

// A test-only record of placed threads which have actually executed and are now yielding,
// blocking or exiting. Recording the outgoing thread retains even short or already retired
// workers; it is evidence of execution on distinct CPUs, not an instantaneous concurrency count.
#[cfg(test)]
static PLACED_EXECUTION: SpinLock<(u64, u64)> = SpinLock::new((0, 0));

#[cfg(test)]
pub fn begin_placed_execution(process: &Arc<Process>) {
	let mut observation = PLACED_EXECUTION.lock();
	assert_eq!(observation.0, 0, "only one placement observation may be armed");
	*observation = (process.header().koid(), 0);
}

#[cfg(test)]
pub fn read_placed_execution() -> u64 {
	PLACED_EXECUTION.lock().1
}

#[cfg(test)]
pub fn end_placed_execution() -> u64 {
	let mut observation = PLACED_EXECUTION.lock();
	let mask = observation.1;
	*observation = (0, 0);
	mask
}

#[cfg(test)]
fn observe_placed_execution(thread: Option<&Thread>) {
	let cpu = current_cpu_id();
	if let Some(thread) = thread
		&& thread.cpu_placement() == Some(cpu)
	{
		let mut observation = PLACED_EXECUTION.lock();
		if observation.0 == thread.process().header().koid() {
			observation.1 |= 1u64 << cpu;
		}
	}
}

#[cfg(test)]
mod placement_tests;
