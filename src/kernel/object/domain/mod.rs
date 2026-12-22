// Domain kernel object and resource accounting.
//
// A Domain is a hierarchical container that groups threads (and, later, whole
// process subtrees) under a shared resource budget. Each Domain owns a
// ResourceAccount that counts and caps the kernel resources the MVP enforces:
// physical memory held, live handles, and live threads.
//
// WHAT `memory` ACTUALLY BOUNDS, stated because it used to claim more than it did. Charged against
// it: MemoryObject bytes, a process's image frames, and the pages a growing stack faults in - the
// frame classes a process holds and can grow. NOT charged against it, deliberately and separately:
//
//   - kernel stacks, which have their own `stack` counter and their own ceiling, because the policy
//     that bounds them (PROP_STACK_LIMIT) is a different policy;
//   - page tables, whose size is a function of the address space the classes above already bound,
//     so charging them would be counting the same thing twice at a worse resolution;
//   - ELF shared pages, because a page shared by four processes has no correct single owner and an
//     attribution rule is a design decision this account does not yet make. The sharing is bounded
//     by MAX_SHARED_CACHE_KEYS instead.
//
// The first of those is a real limit elsewhere; the last is a stated gap rather than an oversight.
// Before this, `memory` had exactly ONE production charge - `MemoryObject::create_in` - while the
// comment above said "physical memory held", so a process's whole image sat outside the limit whose
// name implied it was inside.
//
// Enforcement is at the boundary: the operation that creates a resource
// (*_create, memory_map) atomically charges the account, and either succeeds with
// the resource counted or fails with a typed error - never half-allocated. The
// charge is a compare-and-swap loop so the check-and-add cannot race across
// cores. Cleanup is automatic: dropping an object refunds its charge, so a
// crashed thread's resources are returned without its cooperation.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::process::Process;
use super::{KernelObject, ObjectHeader, ObjectType, impl_kernel_object};
use crate::sync::SpinLock;

// Sentinel limit meaning "no cap" for a resource counter.
pub const UNLIMITED: u64 = u64::MAX;

// The default per-thread stack ceiling: the VA span below USER_STACK_TOP a
// thread's stack may demand-page into. Megabytes are affordable because only
// touched pages cost memory; a Domain policy (PROP_STACK_LIMIT) overrides it.
pub const DEFAULT_STACK_CEILING: u64 = 8 * 1024 * 1024;

// The default ceiling on wait-set registrations a Domain may hold.
//
// A registration is kernel memory a userspace caller decides the size of: one `Arc` reference in
// the set plus one scheduler observer entry, per member, per set. The handle quota does not bound
// it - a set holding 256 members costs the Domain ONE handle - so 256 members times the handle
// limit is what the "bound" actually permitted. This counts the thing itself.
//
// 1024 is four full sets, which is more than any service here builds, and small enough that
// reaching it means something has gone wrong rather than that the system grew.
pub const DEFAULT_WAIT_REGISTRATIONS: u64 = 1024;

// A single counted, capped resource. `used` and `limit` are in bytes or counts
// depending on the resource. All operations are atomic so accounting stays
// correct when several cores charge the same Domain concurrently.
pub struct ResourceCounter {
	used: AtomicU64,
	peak: AtomicU64,
	limit: AtomicU64,
}

impl ResourceCounter {
	const fn new(limit: u64) -> Self {
		Self { used: AtomicU64::new(0), peak: AtomicU64::new(0), limit: AtomicU64::new(limit) }
	}

	pub fn used(&self) -> u64 {
		self.used.load(Ordering::Acquire)
	}

	pub fn peak(&self) -> u64 {
		self.peak.load(Ordering::Acquire)
	}

	pub fn limit(&self) -> u64 {
		self.limit.load(Ordering::Acquire)
	}

	pub fn set_limit(&self, limit: u64) {
		self.limit.store(limit, Ordering::Release);
	}

	// Atomically add `amount` only if it keeps `used` within `limit`. Returns true
	// and applies the charge on success, or false and changes nothing on failure.
	// This is the enforcement primitive: the check and the add are a single CAS.
	fn try_charge(&self, amount: u64) -> bool {
		let limit = self.limit.load(Ordering::Acquire);
		let mut cur = self.used.load(Ordering::Acquire);
		loop {
			let next = cur.saturating_add(amount);
			if limit != UNLIMITED && next > limit {
				return false;
			}
			match self.used.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
				Ok(_) => return true,
				Err(observed) => cur = observed,
			}
		}
	}

	// Atomically add `amount` regardless of the limit. Used by operations that
	// must always succeed (e.g. installing a transferred capability) but still
	// keep the count exact; the limit is enforced at the create boundaries.
	fn charge(&self, amount: u64) {
		// Saturating in the ATOMIC, not only in the value computed from it. `fetch_add`
		// wraps, and the `saturating_add` beneath it only saturated the number used for
		// the peak - so a counter driven past u64::MAX came back as a small number and
		// every limit derived from it was suddenly satisfied.
		//
		// A compare-exchange loop because there is no saturating fetch: read, saturate,
		// swap, retry if someone got there first.
		let mut current = self.used.load(Ordering::Acquire);
		loop {
			let next = current.saturating_add(amount);
			match self.used.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
				Ok(_) => {
					self.peak.fetch_max(next, Ordering::AcqRel);
					return;
				}
				Err(seen) => current = seen,
			}
		}
	}

	fn observe_peak(&self) {
		self.peak.fetch_max(self.used(), Ordering::AcqRel);
	}

	// Return `amount` to the pool, saturating at zero so an accounting slip can
	// never wrap the counter.
	fn uncharge(&self, amount: u64) {
		let mut cur = self.used.load(Ordering::Acquire);
		loop {
			let next = cur.saturating_sub(amount);
			match self.used.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
				Ok(_) => return,
				Err(observed) => cur = observed,
			}
		}
	}
}

// The resource account for a Domain: the three quantities the MVP counts and
// enforces. Memory is in bytes (physical RAM held by MemoryObjects); handles and
// threads are counts.
pub struct ResourceAccount {
	memory: ResourceCounter,
	handles: ResourceCounter,
	threads: ResourceCounter,
	// Pinned DMA memory (bytes) held by this Domain's DmaBuffers. Uncapped by
	// default; a cap is set explicitly so a DMA over-cap fails cleanly.
	dma: ResourceCounter,
	// Bytes of in-transit IPC messages charged to this Domain as the sender, until
	// the receiver takes each message. Uncapped by default; a cap bounds how much a
	// sender can queue (anti-DoS backpressure).
	ipc_queue: ResourceCounter,
	// Wait-set memberships held by this Domain's sets: one per (set, member) pair, charged where
	// the registration is made and given back on `remove` and on the set's `Drop`.
	wait_registrations: ResourceCounter,
	// User stack bytes. `used` counts the stack pages currently mapped across the
	// Domain's processes (the initial top pages plus every demand-paged growth
	// page); `limit` is the PER-THREAD stack ceiling - the VA span below
	// USER_STACK_TOP the fault handler may grow a stack into - not a cap on the
	// sum, so charges are recorded unconditionally (observability, like handles).
	stack: ResourceCounter,
}

impl ResourceAccount {
	const fn new(memory_limit: u64, handle_limit: u64, thread_limit: u64) -> Self {
		Self { memory: ResourceCounter::new(memory_limit), handles: ResourceCounter::new(handle_limit), threads: ResourceCounter::new(thread_limit), dma: ResourceCounter::new(UNLIMITED), ipc_queue: ResourceCounter::new(UNLIMITED), wait_registrations: ResourceCounter::new(DEFAULT_WAIT_REGISTRATIONS), stack: ResourceCounter::new(DEFAULT_STACK_CEILING) }
	}

	// Nothing is charged to it.
	fn is_clear(&self) -> bool {
		[&self.memory, &self.handles, &self.threads, &self.dma, &self.ipc_queue, &self.wait_registrations, &self.stack].iter().all(|counter| counter.used() == 0)
	}

	pub fn memory(&self) -> &ResourceCounter {
		&self.memory
	}

	pub fn dma(&self) -> &ResourceCounter {
		&self.dma
	}

	pub fn ipc_queue(&self) -> &ResourceCounter {
		&self.ipc_queue
	}

	pub fn handles(&self) -> &ResourceCounter {
		&self.handles
	}

	pub fn wait_registrations(&self) -> &ResourceCounter {
		&self.wait_registrations
	}

	pub fn threads(&self) -> &ResourceCounter {
		&self.threads
	}

	pub fn stack(&self) -> &ResourceCounter {
		&self.stack
	}
}

// A Domain is a node in a tree of resource containers. It owns a ResourceAccount
// and links to a parent and children, so limits compose hierarchically (a charge
// counts against the Domain and every ancestor) and a whole subtree can be torn
// down at once. Processes accounted to a Domain are tracked weakly so the Domain
// can terminate them when it is killed. Holding an Arc<Domain> keeps the account
// alive, so an object can refund its charge on drop even after the owning thread
// is gone.
pub struct Domain {
	header: ObjectHeader,
	account: ResourceAccount,
	// Parent in the Domain tree, or None for a standalone/root Domain. Weak so a
	// child does not keep its parent alive; the parent is kept alive by its own
	// parent (up to a root the scheduler holds), so the upgrade succeeds while the
	// child is reachable in the tree.
	parent: Option<Weak<Domain>>,
	// Child Domains, held strongly: a parent owns its subtree.
	children: SpinLock<Vec<Arc<Domain>>>,
	// Processes accounted to this Domain, tracked weakly (their threads hold the
	// strong references). Lets the Domain reach its processes to terminate them.
	processes: SpinLock<Vec<Weak<Process>>>,
	// Set once the Domain is killed; its processes' threads observe this at their
	// next scheduling point and exit.
	killed: AtomicBool,
	// SET WHILE THE SUBTREE IS FROZEN FOR A SLEEP: a child created under a frozen Domain starts frozen, and so does
	// a process registered with one - so nothing escapes a freeze by being created during it.
	frozen: AtomicBool,
}

impl Domain {
	// Create a standalone Domain (no parent) with the given resource caps
	// (UNLIMITED for no cap).
	pub fn new(memory_limit: u64, handle_limit: u64, thread_limit: u64) -> Arc<Self> {
		// A parentless Domain is built at boot only; `new_child` is the syscall path and it is
		// fallible.
		// ALLOC-OK: boot only - the root Domain and the test Domains, before any syscall runs.
		Arc::new(Self { header: ObjectHeader::new(), account: ResourceAccount::new(memory_limit, handle_limit, thread_limit), parent: None, children: SpinLock::new(Vec::new()), processes: SpinLock::new(Vec::new()), killed: AtomicBool::new(false), frozen: AtomicBool::new(false) })
	}

	// The root Domain: no caps, no parent. Kernel threads live here so existing
	// behavior is unchanged; bounded Domains are created explicitly.
	pub fn root() -> Arc<Self> {
		Self::new(UNLIMITED, UNLIMITED, UNLIMITED)
	}

	// Create a child Domain under `parent` with the given caps, linked into the
	// parent's subtree. The child's charges also count against the parent and
	// every ancestor, and killing the parent kills the child.
	// Create a child Domain, unless the parent has been killed.
	//
	// Returns None for a killed parent: a child created under one would never be reached
	// by that kill, and its charges would pass through a parent that is no longer
	// enforcing anything.
	pub fn new_child(parent: &Arc<Domain>, memory_limit: u64, handle_limit: u64, thread_limit: u64) -> Option<Arc<Self>> {
		// FALLIBLY: `SYS_DOMAIN_CREATE` reaches this.
		let child = crate::mem::heap::try_arc(Self { header: ObjectHeader::new(), account: ResourceAccount::new(memory_limit, handle_limit, thread_limit), parent: Some(Arc::downgrade(parent)), children: SpinLock::new(Vec::new()), processes: SpinLock::new(Vec::new()), killed: AtomicBool::new(false), frozen: AtomicBool::new(false) })?;
		// The check is UNDER the same lock as the push, which is what `register_process` was taught
		// and this was not - the doc comment already claimed it. A kill takes a snapshot of the
		// children and then walks it, so a child pushed after the snapshot and before the flag is
		// read survives the kill it was created during, with a parent that is already gone.
		let mut children = parent.children.lock();
		if parent.killed.load(Ordering::Acquire) {
			return None;
		}
		// UNDER THE SAME LOCK THE FREEZE'S WALK READS THE CHILDREN UNDER: a child added after the walk read the
		// list takes the flag here, and one added before it is reached by the walk.
		child.frozen.store(parent.frozen.load(Ordering::Acquire), Ordering::Release);
		// A SLOT NOBODY CAN REACH ANY MORE IS TAKEN OVER before the list grows, so a supervisor that gives every start
		// a Domain of its own can start for as long as the machine is up. In place, because the walks go by index and
		// a sibling that moved would be visited twice or not at all. Not under the root: the boot recovery ladder
		// tells what one configuration started from what it found by where in the root's list it stands.
		if parent.parent.is_some()
			&& let Some(slot) = children.iter_mut().find(|slot| slot.is_retired())
		{
			let retired = core::mem::replace(slot, child.clone());
			drop(children);
			drop(retired);
			return Some(child);
		}
		// BOOKED, NOT BOUNDED. This carried `ALLOC-OK: bounded by the Domain quota`, and a quota says
		// the list will never hold a millionth entry - it says nothing about whether the heap can add
		// the first one under pressure. That is the argument this milestone rejected for the
		// scheduler and for `reserve_dynamic_module_at`, and it was still standing here on a path
		// `SYS_DOMAIN_CREATE` reaches. The function already answers `None`, so a refusal costs
		// nothing: the child is simply never attached, and the caller sees the same failure it
		// already handles.
		if children.try_reserve(1).is_err() {
			return None;
		}
		children.push(child.clone());
		Some(child)
	}

	// WHETHER ONLY THE TREE STILL HOLDS THIS SUBTREE, and nothing in it is still charged. No handle, process or object
	// names any Domain of it, so nothing can be put into it again. EVERY DESCENDANT IS ASKED: a refund climbs by the
	// weak link to the parent, and dropping a Domain above one that is still charged would lose the rest of the way.
	//
	// Asked under the lock of the list this Domain stands in, so no walk can pick it up meanwhile, and each list below
	// it under its own, always from the top down.
	fn is_retired(self: &Arc<Self>) -> bool {
		let idle = Arc::strong_count(self) == 1 && self.children.lock().iter().all(Self::is_retired);
		// Whoever let the last reference go had finished with the account before that.
		core::sync::atomic::fence(Ordering::Acquire);
		idle && Arc::strong_count(self) == 1 && self.account.is_clear()
	}

	pub fn account(&self) -> &ResourceAccount {
		&self.account
	}

	// The parent Domain, if this is not a standalone/root Domain.
	fn parent(&self) -> Option<Arc<Domain>> {
		self.parent.as_ref().and_then(Weak::upgrade)
	}

	// Register a process as accounted to this Domain so it can be terminated when
	// the Domain is killed. Dead weak entries are pruned on the way in so the list
	// stays bounded to live processes.
	// Register a process with this Domain, unless the Domain has been killed.
	//
	// Returns false for a killed Domain. `kill` flags, snapshots the process list, and
	// terminates the snapshot - so a process registered between the snapshot and the flag
	// check that never happened escaped the kill entirely and went on running under a
	// Domain that no longer exists to account for it. The register and the check have to be
	// the same operation, under the list's own lock.
	pub fn register_process(&self, process: &Arc<Process>) -> bool {
		let mut list = self.processes.lock();
		if self.killed.load(Ordering::Acquire) {
			return false;
		}
		list.retain(|weak| weak.strong_count() > 0);
		// A PROCESS CREATED IN A FROZEN SUBTREE STARTS FROZEN - under the list's lock, for `new_child`'s reason.
		if self.frozen.load(Ordering::Acquire) {
			process.set_frozen(true);
		}
		// The same correction as `new_child`: dropping dead entries first makes a growth less likely
		// and does not make it impossible, and a bound is not a booking. `false` is the refusal this
		// function already returns, and `Thread::build` already declines to construct a thread into a
		// process whose registration was refused.
		if list.try_reserve(1).is_err() {
			return false;
		}
		list.push(Arc::downgrade(process));
		true
	}

	// A snapshot of the processes currently accounted to this Domain (for the
	// System Graph). Dead weak references are skipped, so only live processes are
	// returned.
	//
	#[cfg(test)]
	pub fn live_processes(&self) -> Vec<Arc<Process>> {
		// ALLOC-OK: the System Graph dump, as above.
		self.processes.lock().iter().filter_map(Weak::upgrade).collect()
	}

	// A BATCH of live processes, into storage the caller already has.
	//
	// Neither list is ever shortened - `register_process` and the child registration append, or put a
	// new child where one that nobody can reach stood - so a walk by index sees every entry that
	// existed when it started and any that arrive behind it while it runs. The lock is released before the caller touches what it was given: terminating a process
	// refunds handles to this Domain, which would re-enter the lock this walk holds.
	pub fn processes_from(&self, from: usize, out: &mut [Option<Arc<Process>>]) -> (usize, usize) {
		let list = self.processes.lock();
		let mut written = 0;
		let mut at = from;
		while at < list.len() && written < out.len() {
			if let Some(process) = list[at].upgrade() {
				out[written] = Some(process);
				written += 1;
			}
			at += 1;
		}
		(written, at)
	}

	// The same, for the child Domains.
	pub fn children_from(&self, from: usize, out: &mut [Option<Arc<Domain>>]) -> (usize, usize) {
		let list = self.children.lock();
		let mut written = 0;
		let mut at = from;
		while at < list.len() && written < out.len() {
			out[written] = Some(list[at].clone());
			written += 1;
			at += 1;
		}
		(written, at)
	}

	// FREEZE OR THAW THIS DOMAIN'S SUBTREE: every Domain's flag and every process's, in batches as `kill` walks
	// them. A thaw wakes each process's parked threads, which park on its koid.
	pub fn set_frozen(&self, on: bool) {
		{
			// The flag is set under the process list's lock, which `register_process` reads it under.
			let _list = self.processes.lock();
			self.frozen.store(on, Ordering::Release);
		}
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Process>>; 8] = [const { None }; _];
			let (written, next) = self.processes_from(at, &mut batch);
			for slot in batch.iter_mut().take(written) {
				if let Some(process) = slot.take() {
					process.set_frozen(on);
					if !on {
						crate::sched::wake_object(process.header().koid());
					}
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Domain>>; 8] = [const { None }; _];
			let (written, next) = {
				// Read under the children's lock, which `new_child` sets a new child's flag under.
				self.children_from(at, &mut batch)
			};
			for slot in batch.iter_mut().take(written) {
				if let Some(child) = slot.take() {
					child.set_frozen(on);
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
	}

	pub fn is_frozen(&self) -> bool {
		self.frozen.load(Ordering::Acquire)
	}

	// WHETHER NO THREAD OF THE SUBTREE IS EXECUTING USER CODE: every live thread blocked - in a wait, or parked by the
	// freeze - or exited. A thread Running or Ready may still reach user mode before its next preemption parks it.
	pub fn quiescent(&self) -> bool {
		use crate::object::thread::ThreadState;
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Process>>; 8] = [const { None }; _];
			let (written, next) = self.processes_from(at, &mut batch);
			for slot in batch.iter_mut().take(written) {
				let Some(process) = slot.take() else { continue };
				let mut from = 0;
				loop {
					let mut threads: [Option<Arc<crate::object::thread::Thread>>; 8] = [const { None }; _];
					let (count, after) = process.live_threads_from(from, &mut threads);
					for thread in threads.iter_mut().take(count) {
						if let Some(thread) = thread.take()
							&& matches!(thread.state(), ThreadState::Running | ThreadState::Ready)
						{
							return false;
						}
					}
					if count == 0 && after == from {
						break;
					}
					from = after;
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Domain>>; 8] = [const { None }; _];
			let (written, next) = self.children_from(at, &mut batch);
			for slot in batch.iter_mut().take(written) {
				if let Some(child) = slot.take()
					&& !child.quiescent()
				{
					return false;
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
		true
	}

	// Kill this Domain and its entire subtree: mark every Domain killed and
	// terminate every process accounted to them, refunding their resources. The
	// terminated processes' threads observe the kill at their next scheduling
	// point and exit, releasing the last references.
	pub fn kill(&self) {
		self.killed.store(true, Ordering::Release);
		// Upgrade and act outside the lock so termination (which refunds handles
		// to this Domain) does not re-enter a held lock.
		//
		// IN BATCHES, so the walk does not allocate. This built two `Vec`s by `collect`, and killing
		// a Domain is what a supervisor does when things are already going wrong - frequently
		// because memory ran out. An allocation on the path that reclaims memory is the one that
		// must not be there, and the gate could not see it: `collect` was outside what it looked at.
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Process>>; 8] = [const { None }; _];
			let (written, next) = self.processes_from(at, &mut batch);
			for slot in batch.iter_mut().take(written) {
				if let Some(process) = slot.take() {
					process.terminate();
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
		let mut at = 0;
		loop {
			let mut batch: [Option<Arc<Domain>>; 8] = [const { None }; _];
			let (written, next) = self.children_from(at, &mut batch);
			for slot in batch.iter_mut().take(written) {
				if let Some(child) = slot.take() {
					child.kill();
				}
			}
			if written == 0 && next == at {
				break;
			}
			at = next;
		}
	}

	// Hierarchical charging. A charge counts against this Domain and every
	// ancestor, so a process exceeds neither its own Domain's limit nor any
	// ancestor's aggregate. The enforced (try_*) charges roll back the level
	// already charged if an ancestor refuses. The per-resource methods are thin
	// delegates over three generic walkers that take a counter selector.

	// Charge `amount` against `select`'s counter on this Domain and every ancestor,
	// enforcing each level's cap; on an ancestor's refusal, roll back the levels
	// already charged and return false.
	fn try_charge_hier(&self, amount: u64, select: &dyn Fn(&ResourceAccount) -> &ResourceCounter) -> bool {
		if !select(&self.account).try_charge(amount) {
			return false;
		}
		if let Some(parent) = self.parent() {
			if !parent.try_charge_hier(amount, select) {
				select(&self.account).uncharge(amount);
				return false;
			}
		}
		select(&self.account).observe_peak();
		true
	}

	// Charge `amount` against `select`'s counter on this Domain and every ancestor
	// unconditionally (the limit is enforced at the create boundaries); keeps every
	// level's count exact.
	fn charge_hier(&self, amount: u64, select: &dyn Fn(&ResourceAccount) -> &ResourceCounter) {
		select(&self.account).charge(amount);
		if let Some(parent) = self.parent() {
			parent.charge_hier(amount, select);
		}
	}

	// Return `amount` to `select`'s counter on this Domain and every ancestor.
	fn uncharge_hier(&self, amount: u64, select: &dyn Fn(&ResourceAccount) -> &ResourceCounter) {
		select(&self.account).uncharge(amount);
		if let Some(parent) = self.parent() {
			parent.uncharge_hier(amount, select);
		}
	}

	pub fn try_charge_memory(&self, bytes: u64) -> bool {
		self.try_charge_hier(bytes, &|a: &ResourceAccount| a.memory())
	}

	pub fn uncharge_memory(&self, bytes: u64) {
		self.uncharge_hier(bytes, &|a: &ResourceAccount| a.memory());
	}

	pub fn try_charge_dma(&self, bytes: u64) -> bool {
		self.try_charge_hier(bytes, &|a: &ResourceAccount| a.dma())
	}

	pub fn uncharge_dma(&self, bytes: u64) {
		self.uncharge_hier(bytes, &|a: &ResourceAccount| a.dma());
	}

	pub fn try_charge_ipc_queue(&self, bytes: u64) -> bool {
		self.try_charge_hier(bytes, &|a: &ResourceAccount| a.ipc_queue())
	}

	pub fn uncharge_ipc_queue(&self, bytes: u64) {
		self.uncharge_hier(bytes, &|a: &ResourceAccount| a.ipc_queue());
	}

	pub fn try_charge_handle(&self) -> bool {
		self.try_charge_hier(1, &|a: &ResourceAccount| a.handles())
	}

	// One wait-set membership. Charged by `WaitSet::add`, given back by `remove` and by `Drop`.
	pub fn try_charge_wait_registration(&self) -> bool {
		self.try_charge_hier(1, &|a: &ResourceAccount| a.wait_registrations())
	}

	pub fn uncharge_wait_registrations(&self, count: u64) {
		self.uncharge_hier(count, &|a: &ResourceAccount| a.wait_registrations());
	}

	pub fn charge_handle(&self) {
		self.charge_hier(1, &|a: &ResourceAccount| a.handles());
	}

	pub fn uncharge_handles(&self, count: u64) {
		self.uncharge_hier(count, &|a: &ResourceAccount| a.handles());
	}

	pub fn try_charge_thread(&self) -> bool {
		self.try_charge_hier(1, &|a: &ResourceAccount| a.threads())
	}

	pub fn charge_thread(&self) {
		self.charge_hier(1, &|a: &ResourceAccount| a.threads());
	}

	pub fn uncharge_thread(&self) {
		self.uncharge_hier(1, &|a: &ResourceAccount| a.threads());
	}

	// Stack bytes are recorded unconditionally (the limit is the per-thread VA
	// ceiling, not a cap on the sum - see ResourceAccount::stack).
	pub fn charge_stack(&self, bytes: u64) {
		self.charge_hier(bytes, &|a: &ResourceAccount| a.stack());
	}

	pub fn uncharge_stack(&self, bytes: u64) {
		self.uncharge_hier(bytes, &|a: &ResourceAccount| a.stack());
	}
}

impl_kernel_object!(Domain, Domain);

#[cfg(test)]
mod tests;
