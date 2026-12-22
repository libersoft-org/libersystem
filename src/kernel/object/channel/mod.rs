// Channel: the kernel's basic IPC object.
//
// A Channel is one end of a connected pair. A message written to one end is
// delivered to the peer's inbox and read from there. Both operations are
// non-blocking, which is the kernel's async IPC core: send() and recv() never
// wait. Waiting (blocking until an endpoint is readable) is layered on top by the
// scheduler later; for now a caller that gets WouldBlock cooperatively yields and
// retries.
//
// A message carries a small byte payload plus zero or more transferred
// capabilities (moved out of the sender's handle table and into the receiver's).
// WHO SENT IT is answered by which channel it arrived on: a server here mints a
// separate connection per client rather than sharing one endpoint among them.

use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};

use super::domain::Domain;
use super::handle::Capability;
use super::{KernelObject, ObjectHeader, ObjectType, impl_kernel_object};
use crate::sched;
use crate::sync::SpinLock;

// Default bounded queue depth per endpoint. A full queue makes send report Full,
// the backpressure signal - a message is never silently dropped. A creator that
// knows its traffic picks its own depth (create_with_depth); this is the default.
const CHANNEL_QUEUE_DEFAULT: usize = 64;
// The deepest queue a creator may ask for: bounds the kernel memory one channel
// can pin through queued messages.
const CHANNEL_QUEUE_MAX: usize = 4096;

// Outcome of a non-blocking channel operation that did not complete.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChannelError {
	// The peer endpoint is gone; no further progress is possible.
	PeerClosed,
	// The peer's queue is at its limit (send): back off and retry.
	Full,
	// No message is waiting (recv) while the peer is still open: retry later.
	Empty,
}

// The next message identity. Monotonic and global rather than per-channel: a receiver looks at the
// head of one queue and then takes from that same queue, so per-channel would be enough - but an id
// that is unique across the system cannot be confused with one from anywhere else, and the counter
// costs one relaxed increment per send. It starts at 1 so that 0 is never a real message.
static NEXT_MESSAGE_ID: AtomicU64 = AtomicU64::new(1);

// A unit of IPC: a byte payload and the capabilities it transfers.
pub struct Message {
	// What makes "take THIS message" expressible.
	//
	// A receiver has to know a message's shape before it can take it - how many bytes it must have
	// room for, how many handle slots it must reserve - and it cannot learn that without looking
	// first. Between the looking and the taking, a second receiver on the same endpoint may take
	// the message that was looked at, so what the first receiver then gets is a DIFFERENT message
	// it never inspected. `recv_identified` closes that by naming the message it agreed to.
	pub id: u64,
	pub bytes: Vec<u8>,
	pub caps: Vec<Capability>,
	// The sender's Domain charged for this message's queued bytes (and the amount),
	// refunded when the message is taken (recv) or dropped (channel close). None when
	// the send was not accounted (internal kernel IPC).
	queue_charge: Option<QueueCharge>,
	// True while this message is OFF the queue but still counted against its depth: a receive that
	// has taken it and not yet committed the delivery.
	//
	// The slot travels with the message exactly as the byte charge above does, and for the same
	// reason. A receive takes the message before it knows whether it can deliver it, so between the
	// take and the put-back the queue looks like it has room it does not have - and a sender that
	// takes that room leaves the endpoint holding more than its limit once the message comes back.
	// One message deeper per failed copy, and the copy fails when userspace passes a bad buffer,
	// which makes the depth bound something ring 3 can walk past at will.
	//
	// Released by `Channel::commit_delivery` (the delivery happened, the slot is really free) or by
	// `Channel::return_to_head` (the message is back on the queue, occupying the slot it never gave
	// up). Every `recv_identified` must reach exactly one of the two; the drop below says so.
	slot_reserved: bool,
	// WHEN IT WAS QUEUED, on the monotonic clock `SYS_CLOCK_GET` answers from.
	//
	// A receiver that judges an answer against a deadline has only its own clock at the moment it
	// READS, and a receiver with other work to do reads late: the answer then looks late although it
	// was not. Only the enqueue knows when the message came, so the enqueue writes it - `send_inner`,
	// under the receiver's inbox lock, which is what makes the stamps along one queue nondecreasing.
	//
	// PRIVATE, and no constructor takes one: a time the sender could name is a deadline the sender
	// could move. It travels with the message through `return_to_head`, because a copy that failed did
	// not make the message arrive again.
	arrived: u64,
}

impl Message {
	pub fn new(bytes: Vec<u8>, caps: Vec<Capability>) -> Self {
		Self { id: NEXT_MESSAGE_ID.fetch_add(1, Ordering::Relaxed), bytes, caps, queue_charge: None, slot_reserved: false, arrived: 0 }
	}

	// The tick this message was queued at. Zero on a message that was never sent.
	pub fn arrived(&self) -> u64 {
		self.arrived
	}

	// Charge this message's byte length to `domain`'s in-transit IPC quota, to be
	// held until the message is taken or dropped. Returns false (charging nothing)
	// if `domain` is at its queue cap - the backpressure signal.
	fn charge_queue(&mut self, domain: &Arc<Domain>) -> bool {
		let bytes = self.bytes.len() as u64;
		if !domain.try_charge_ipc_queue(bytes) {
			return false;
		}
		self.queue_charge = Some(QueueCharge { domain: domain.clone(), bytes });
		true
	}

	// Release the queued-bytes charge: delivery is committed, or the message is being destroyed.
	//
	// Public because the commit point is the SYSCALL's, not this module's: the message is off the
	// queue and in hand well before the caller knows whether it can take it, and a message that goes
	// back to the head must go back still accounted for.
	pub fn release_queue_charge(&mut self) {
		self.take_queue_charge();
	}

	// Refund and clear any queued-bytes charge. Called when the message leaves the
	// queue: by recv on the way out, or when a closing endpoint drops its inbox.
	fn take_queue_charge(&mut self) {
		drop(self.queue_charge.take());
	}
}

// A CHARGE THAT STILL EXISTS REFUNDS ITSELF WHEN IT DIES.
//
// The queued-bytes charge was moved from the dequeue to the delivery commit, which was right - a
// receive that failed its copy used to put an uncharged message back past the limit - and it made
// the refund something a caller owes. `Channel::recv` is a receive path with no commit, so every
// message the kernel read that way left its sender's Domain permanently charged for bytes queued
// nowhere. The boot-chain drain, the crash channel and both non-x86 boot paths all read that way,
// and a service whose kernel-side peer reads it in a loop walks its own IPC quota down until its
// sends fail with `Full` against an empty queue, with nothing reporting why.
//
// So the refund is structural, and it lives on the CHARGE rather than on the `Message`: a `Drop` on
// the message itself would make the message un-destructurable, and forty call sites move `bytes`
// and `caps` out of one. The explicit `release_queue_charge` at the commit point stays - it frees
// the sender's quota at the moment delivery is certain rather than whenever the message happens to
// be dropped - but it is an OPTIMISATION over this, not the only thing standing between the kernel
// and a slow leak. Any future path that takes a message and returns early is covered.
struct QueueCharge {
	domain: Arc<Domain>,
	bytes: u64,
}

impl Drop for QueueCharge {
	fn drop(&mut self) {
		self.domain.uncharge_ipc_queue(self.bytes);
	}
}

pub struct Channel {
	header: ObjectHeader,
	// Messages waiting to be read at this endpoint (the peer pushes here).
	inbox: SpinLock<VecDeque<Message>>,
	// The bounded depth of this endpoint's inbox: a send to it reports Full at
	// this many queued messages.
	limit: usize,
	// Messages taken from this inbox by a receive that has not committed its delivery yet. They are
	// not in the deque and they still occupy their slots, so the depth a send is measured against is
	// `inbox.len() + in_flight` - see `Message::slot_reserved`.
	//
	// ONLY EVER TOUCHED WHILE HOLDING `inbox`, which is what makes "look at the depth, then take a
	// slot" one indivisible step. The atomic is for interior mutability, not for ordering: an
	// ordinary `usize` would need a second lock, and a second lock is a second thing to get wrong.
	in_flight: AtomicUsize,
	// The peer endpoint, held weakly so the two ends do not form a reference
	// cycle. Upgrading fails once the peer has been dropped (its handles closed).
	peer: SpinLock<Option<Weak<Channel>>>,
	// This endpoint's identity in the conformance trace. The model's `queue` is ONE channel's, so
	// every queue action says whose inbox it touched - see `object::trace`.
	trace_id: u16,
}

// Hands out the trace identities above. Wrapping is deliberate and harmless: the trace is read one
// recording at a time, and two endpoints that share a number across 32767 creations are not both
// alive inside one.
static NEXT_CHANNEL_TRACE: AtomicUsize = AtomicUsize::new(0);

fn next_channel_trace() -> u16 {
	let n = NEXT_CHANNEL_TRACE.fetch_add(1, Ordering::Relaxed);
	super::trace::CHANNEL_PARTY | (n as u16 & 0x7fff)
}

impl Channel {
	// Create a connected pair of endpoints with the default queue depth.
	//
	// INFALLIBLE, and deliberately: its callers are the boot chain and the tests, where a heap too
	// short to hold two channel endpoints is a failed boot or a failed test either way. The syscall
	// path uses `try_create_with_depth`, and this wrapper is where that choice is stated rather than
	// buried in an `Arc::new` somewhere.
	pub fn create() -> (Arc<Channel>, Arc<Channel>) {
		Self::try_create_with_depth(0).expect("a channel pair at boot")
	}

	// Create a connected pair whose endpoints queue up to `depth` messages each
	// (0 = the default depth; anything else is clamped to the sane band).
	//
	// FALLIBLY: `SYS_CHANNEL_CREATE` reaches this, and `Arc::new` aborts the kernel when the heap is
	// short - a denial of service needing no privilege at all.
	pub fn try_create_with_depth(depth: usize) -> Option<(Arc<Channel>, Arc<Channel>)> {
		let limit = if depth == 0 { CHANNEL_QUEUE_DEFAULT } else { depth.clamp(1, CHANNEL_QUEUE_MAX) };
		let a = crate::mem::heap::try_arc(Channel { header: ObjectHeader::new(), inbox: SpinLock::new(VecDeque::new()), limit, in_flight: AtomicUsize::new(0), peer: SpinLock::new(None), trace_id: next_channel_trace() })?;
		let b = crate::mem::heap::try_arc(Channel { header: ObjectHeader::new(), inbox: SpinLock::new(VecDeque::new()), limit, in_flight: AtomicUsize::new(0), peer: SpinLock::new(None), trace_id: next_channel_trace() })?;
		*a.peer.lock() = Some(Arc::downgrade(&b));
		*b.peer.lock() = Some(Arc::downgrade(&a));
		Some((a, b))
	}

	// This endpoint's depth against its limit: what is queued plus what a receive is holding but has
	// not delivered. The caller must hold `inbox` - it passes it in to say so.
	fn depth(&self, inbox: &VecDeque<Message>) -> usize {
		inbox.len() + self.in_flight.load(Ordering::Relaxed)
	}

	fn peer(&self) -> Option<Arc<Channel>> {
		self.peer.lock().as_ref().and_then(|w| w.upgrade())
	}

	/// The identity of the endpoint a send through this one reaches, or `None` once it is gone.
	///
	/// FOR SAYING WHICH OBJECT A MESSAGE WENT TO. A channel's two ends are ordinary objects with
	/// ordinary identities, and a delivery that cannot be traced to one of them is a delivery nobody
	/// can reason about - which is a state this tree has been in once, for a day.
	pub fn peer_koid(&self) -> Option<u64> {
		self.peer().map(|peer| peer.header.koid())
	}

	/// How many messages this endpoint has handed its peer that the peer has not taken yet, or `None`
	/// once the peer is gone.
	///
	/// FOR TELLING "IT WAS DELIVERED AND NOBODY READ IT" FROM "IT NEVER ARRIVED" AND FROM "IT WAS READ
	/// AND ACTED ON". A sender that can only report that its own send succeeded leaves those three as
	/// one answer, and a machine whose chassis button appears dead is exactly where that costs a day -
	/// see `platform_event::check_unread`.
	pub fn peer_unread(&self) -> Option<usize> {
		self.peer().map(|peer| peer.inbox.lock().len())
	}

	// True once the peer endpoint has been closed.
	pub fn is_peer_closed(&self) -> bool {
		self.peer().is_none()
	}

	// True if a recv on this endpoint would not block: a message is queued, or the
	// peer has closed (recv then reports PeerClosed). The readiness `wait` tests.
	pub fn is_readable(&self) -> bool {
		!self.inbox.lock().is_empty() || self.is_peer_closed()
	}

	// True if a send through this endpoint would not report Full: the peer's queue
	// has room. A gone peer also counts as ready, so a sender blocked for room
	// wakes and observes PeerClosed from the send instead of waiting forever. The
	// readiness a WAIT_WRITABLE `wait` tests - the sender's half of backpressure.
	pub fn is_writable(&self) -> bool {
		match self.peer() {
			Some(peer) => {
				let inbox = peer.inbox.lock();
				peer.depth(&inbox) < peer.limit
			}
			None => true,
		}
	}

	// Deliver a message to the peer's inbox. Non-blocking: Full if the peer's
	// queue is at its limit, PeerClosed if the peer is gone. Internal kernel IPC;
	// the queued bytes are not charged to any Domain.
	pub fn send(&self, msg: Message) -> Result<(), ChannelError> {
		self.send_inner(msg, None).map_err(|(err, _)| err)
	}

	// Like `send`, but charge the queued bytes to `sender`'s in-transit IPC quota
	// (refunded when the message is received or the channel closes). Returns Full -
	// the backpressure signal - if `sender` is at its queue cap.
	#[cfg(test)]
	pub fn send_charged(&self, msg: Message, sender: &Arc<Domain>) -> Result<(), ChannelError> {
		self.send_inner(msg, Some(sender)).map_err(|(err, _)| err)
	}

	// The same, returning the capabilities the message carried when it could not be sent.
	//
	// A send that fails takes the message with it, and with the message the capabilities
	// it was carrying - which the sender had already given up. That is a capability
	// LOST: not duplicated, not leaked, gone, with the sender told only "would block".
	// A caller doing a real transfer needs them back to put them where they were.
	pub fn send_charged_or_return(&self, msg: Message, sender: &Arc<Domain>) -> Result<(), (ChannelError, Vec<Capability>)> {
		self.send_inner(msg, Some(sender))
	}

	fn send_inner(&self, mut msg: Message, sender: Option<&Arc<Domain>>) -> Result<(), (ChannelError, Vec<Capability>)> {
		// See `refuse_next_enqueue_allocations`.
		let Some(peer) = self.peer() else {
			return Err((ChannelError::PeerClosed, msg.caps));
		};
		{
			let mut inbox = peer.inbox.lock();
			if peer.depth(&inbox) >= peer.limit {
				return Err((ChannelError::Full, msg.caps));
			}
			// ROOM IN THE RING BEFORE THE CHARGE, and before anything is committed.
			//
			// The depth check above and the quota below both pass on a queue whose RING is full:
			// `VecDeque::push_back` then grows it, infallibly, on every userspace send. Ring 3
			// reaches this by making an ordinary IPC call against a short heap, and the answer was a
			// kernel abort - which is the class K06 names, on the busiest syscall path there is.
			//
			// Reserved first so the failure costs nothing: a charge taken and then given back is
			// two more places for the accounting to be wrong.
			if enqueue_allocation_refused() || inbox.try_reserve(1).is_err() {
				return Err((ChannelError::Full, msg.caps));
			}
			// Charge only once space is assured, so a refused message charges nothing.
			if let Some(domain) = sender {
				if !msg.charge_queue(domain) {
					return Err((ChannelError::Full, msg.caps));
				}
			}
			super::trace::channel_event(super::trace::ENQUEUE, peer.trace_id, msg.id, 0, peer.limit as u32, super::trace::OK);
			// Stamped with nothing left that could refuse it, so a stamp exists exactly for a message
			// that is queued - see `Message::arrived`.
			msg.arrived = crate::arch::apic::ticks();
			inbox.push_back(msg);
		}
		// The peer endpoint is now readable: wake any thread blocked waiting on it - a MESSAGE, which
		// is the one wake the frame account tells apart from the rest.
		sched::wake_object_for(peer.header.koid(), perfbuf::WOKEN_BY_MESSAGE);
		Ok(())
	}

	// This endpoint's queue bound and current depth, for the tests that are about the bound itself.
	#[cfg(test)]
	pub fn queue_limit(&self) -> usize {
		self.limit
	}

	#[cfg(test)]
	pub fn queued(&self) -> usize {
		self.inbox.lock().len()
	}

	// Slots held by receives that have not committed. Zero once every receive has ended, which is
	// the invariant that keeps the bound from drifting shut over a machine's uptime.
	#[cfg(test)]
	pub fn in_flight(&self) -> usize {
		self.in_flight.load(Ordering::Relaxed)
	}

	// Take the next message from this endpoint's inbox. Non-blocking: Empty if
	// nothing is queued (peer still open), PeerClosed once the peer is gone and
	// the inbox has drained. Queued messages are always delivered first.
	pub fn recv(&self) -> Result<Message, ChannelError> {
		let popped = {
			let mut inbox = self.inbox.lock();
			let was_full = self.depth(&inbox) >= self.limit;
			inbox.pop_front().map(|msg| (msg, was_full))
		};
		if let Some((mut msg, was_full)) = popped {
			// THIS RECEIVE IS THE COMMIT. There is no rollback here and no put-back: the message
			// leaves with the caller, so the dequeue IS the point of no return, and the charge is
			// released now rather than owed to a commit that never comes. `recv_identified` is the
			// transactional twin - it can refuse and return the message to the head, so its charge
			// travels with the message until `commit_delivery`. Two receives that differ in who owes
			// the refund, told apart only by which one a caller reached for, is how this went wrong;
			// both definitions say which they are.
			msg.release_queue_charge();
			// The charge STAYS with the message until delivery commits (in the OTHER receive).
			//
			// It used to be refunded here, on the way out of the queue, and a receive that then
			// failed its copy to userspace put the message back through `return_to_head` - uncharged,
			// and past the limit. One receiver at a time that is "one over for an instant"; nothing
			// serialises these, so N receivers failing their copies concurrently push N messages past
			// the limit with none of them accounted. The refund belongs at the point of no return,
			// which is where the caller now performs it.
			// The queue just left its full state: the peer endpoint is writable again,
			// so wake any sender blocked (WAIT_WRITABLE) waiting for room.
			if was_full {
				if let Some(peer) = self.peer() {
					sched::wake_object(peer.header.koid());
				}
			}
			return Ok(msg);
		}
		if self.is_peer_closed() { Err(ChannelError::PeerClosed) } else { Err(ChannelError::Empty) }
	}

	// Take the head of the queue if it is still the message `id` names AND it fits.
	//
	// `peek_shape` then `recv` is two operations under two separate locks, and a second receiver on
	// the same endpoint can take the peeked message in between. What arrives is then a DIFFERENT
	// message, and the caller has already decided what it can hold: the copy afterwards uses the
	// received length, so a receiver that declared a hundred bytes could be handed a megabyte and
	// the kernel would write all of it into a buffer it validated for a hundred. That is a
	// kernel-to-userspace overrun reachable from ring 3 with two threads and no special timing.
	//
	// The reservation had the same shape: capabilities were counted from the peeked message and
	// installed from the received one, so a receive could install more handles than the quota it
	// paid for - and when the recv then failed, the reservation was never given back.
	//
	// One lock, one decision, one dequeue. A message that does not fit is left where it is and the
	// caller is told what it would have needed, which is the same answer `peek_shape` was giving
	// and now cannot go stale between the asking and the taking.
	//
	// `recv_if_fits` - what this replaces - closed the race that mattered and left one open. It
	// refused a message that did not fit and took whatever was at the head otherwise, so a caller
	// that had reserved room for the message it PEEKED could still be handed a different one, as
	// long as that one also fitted. For the byte length that was harmless (the receiver's buffer
	// was big enough either way); for the capability count it was not, because the reservation is
	// exact and a message carrying fewer caps than reserved leaves quota held for nothing, while
	// one carrying more cannot be installed at all.
	//
	// Naming the message removes the class rather than another instance of it: the caller inspects
	// a message, decides about THAT message, and either gets it or is told it is gone.
	// Put a taken message back at the head of the queue, because it could not be DELIVERED.
	//
	// A receive was made transactional in its handle resources: peek, reserve, take the same
	// message or none. The exception table then opened a second boundary behind it - the queue against the
	// caller's memory - and that one was not transactional at all: the message came off the queue,
	// the copy into userspace was allowed to be short, and the syscall reported the length it had
	// been asked for. The message was gone and the caller had part of it and no way to know.
	//
	// A short copy there means the caller unmapped its own buffer, which is the caller's doing and
	// not a reason to destroy a message somebody else sent. So it goes back where it was: at the
	// FRONT, because it was the front, which restores the order exactly unless another receiver has
	// taken the new head in between - and that is a receiver making progress, not a reordering this
	// endpoint promised not to have.
	//
	// The message goes back UNCHARGED. `recv_identified` refunded the sender's queued-bytes quota on
	// the way out and the domain that paid it is no longer reachable from here, so re-taking the
	// charge would mean threading the sender through a path that exists only for a caller that broke
	// its own buffer. The cost is an accounting entry one message light until this one is read; the
	// alternative is destroying a message the sender was told was delivered.
	//
	// It goes back CHARGED, which is what makes the count honest: the queued-bytes charge is no
	// longer refunded on the way out of the queue, so a message returned here was never unaccounted
	// and the domain's `ipc_queue` figure never understated what is outstanding.
	pub fn return_to_head(&self, mut message: Message) {
		super::trace::channel_event(super::trace::RETURN_TO_HEAD, self.trace_id, message.id, super::trace::actor(), self.limit as u32, super::trace::OK);
		{
			let mut inbox = self.inbox.lock();
			// Back into the slot it never gave up: the reservation becomes a queued message again,
			// so the depth is what it was before the receive and never one more.
			if core::mem::take(&mut message.slot_reserved) {
				self.in_flight.fetch_sub(1, Ordering::Relaxed);
			}
			// ALLOC-OK: the message came OFF this deque a moment ago, so the slot it is going back into is the one it left.
			inbox.push_front(message);
		}
		sched::wake_object(self.header.koid());
	}

	// The delivery happened: release the sender's queued-bytes charge AND the queue slot the message
	// was holding, and wake a sender that was waiting for the room this frees.
	//
	// THE COMMIT POINT, and it is the syscall's rather than this module's - the message is in hand
	// well before the caller knows whether it can take it. Past here the message cannot go back, so
	// this is the only place besides `return_to_head` where a receive ends.
	pub fn commit_delivery(&self, message: &mut Message) {
		super::trace::channel_event(super::trace::COMMIT_DELIVERY, self.trace_id, message.id, super::trace::actor(), self.limit as u32, super::trace::OK);
		message.release_queue_charge();
		let freed = {
			let inbox = self.inbox.lock();
			if core::mem::take(&mut message.slot_reserved) {
				let was = self.in_flight.fetch_sub(1, Ordering::Relaxed);
				// The endpoint was at its limit and is not any more: the peer can send again.
				inbox.len() + was >= self.limit
			} else {
				false
			}
		};
		if freed {
			if let Some(peer) = self.peer() {
				sched::wake_object(peer.header.koid());
			}
		}
	}

	pub fn recv_identified(&self, id: u64, bytes_cap: usize, cap_slots: usize) -> Result<Message, RecvRefusal> {
		let popped = {
			let mut inbox = self.inbox.lock();
			match inbox.front() {
				// Somebody else took it, or it was never the head. Not an error: the caller peeks
				// again and decides about whatever is there now.
				Some(msg) if msg.id != id => return Err(RecvRefusal::Superseded),
				Some(msg) if msg.bytes.len() > bytes_cap => return Err(RecvRefusal::TooLarge),
				Some(msg) if msg.caps.len() > cap_slots => return Err(RecvRefusal::TooManyCaps),
				Some(_) => inbox.pop_front().map(|mut msg| {
					// The slot goes with it. Nothing is announced as free here: the message can
					// still come back, and a sender told there is room would be told the truth for
					// exactly as long as it takes the delivery to fail.
					self.in_flight.fetch_add(1, Ordering::Relaxed);
					msg.slot_reserved = true;
					msg
				}),
				None => None,
			}
		};
		if let Some(msg) = popped {
			super::trace::channel_event(super::trace::DEQUEUE, self.trace_id, msg.id, super::trace::actor(), self.limit as u32, super::trace::OK);
			// As above: the charge travels with the message and is released when delivery commits.
			return Ok(msg);
		}
		at_race_point(self, RacePoint::TakeFoundNothing);
		if !self.is_peer_closed() {
			return Err(RecvRefusal::Gone(ChannelError::Empty));
		}
		// Another receiver took the head this caller looked at. What is queued now is a message it has
		// not looked at, which is what `Superseded` means - see `confirmed_head_after_close`.
		match self.confirmed_head_after_close() {
			Some(_) => Err(RecvRefusal::Superseded),
			None => Err(RecvRefusal::Gone(ChannelError::PeerClosed)),
		}
	}

	// The byte length of the next pending message without dequeuing it, so a
	// receiver can size its buffer exactly before the recv.
	pub fn peek_len(&self) -> Result<usize, ChannelError> {
		self.peek_shape().map(|(bytes, _)| bytes)
	}

	// The next message's payload size AND capability count, without taking it.
	//
	// A receive that dequeues first and only then discovers it cannot deliver has already
	// destroyed the message: a buffer one byte too small, or a handle table with no room
	// for the capabilities, and the message is gone with an error returned. A caller
	// cannot retry what no longer exists. Both numbers have to be knowable BEFORE the
	// message leaves the queue.
	pub fn peek_shape(&self) -> Result<(usize, usize), ChannelError> {
		self.peek_identified().map(|(_, bytes, caps)| (bytes, caps))
	}

	// The same, plus the identity that lets a caller act on the message it just looked at.
	pub fn peek_identified(&self) -> Result<(u64, usize, usize), ChannelError> {
		if let Some(shape) = self.head_shape() {
			return Ok(shape);
		}
		at_race_point(self, RacePoint::PeekFoundNothing);
		if !self.is_peer_closed() {
			return Err(ChannelError::Empty);
		}
		self.confirmed_head_after_close().ok_or(ChannelError::PeerClosed)
	}

	// The identity and shape of whatever is at the head now.
	fn head_shape(&self) -> Option<(u64, usize, usize)> {
		let inbox = self.inbox.lock();
		let msg = inbox.front()?;
		super::trace::channel_event(super::trace::PEEK, self.trace_id, msg.id, super::trace::actor(), self.limit as u32, super::trace::OK);
		Some((msg.id, msg.bytes.len(), msg.caps.len()))
	}

	// The head once more, for a caller that found the inbox empty and THEN found the peer gone.
	//
	// AN EMPTY INBOX AND A CLOSED PEER, SEEN IN THAT ORDER, ARE NOT A DRAINED CHANNEL. The two are
	// looked at one after the other with the lock released in between, and a peer that sends its last
	// message and goes does both in that gap: the message was queued and the receiver was told
	// `PeerClosed`, after which nobody reads the channel again. A driver's `STOPPED`, or the reason it
	// refused its bind, is exactly such a last message.
	//
	// Looking again is enough and needs no loop. A peer that is gone cannot send, so nothing can be
	// queued after this look, and what it finds is the end of the channel either way.
	fn confirmed_head_after_close(&self) -> Option<(u64, usize, usize)> {
		// The peer's count going to zero is read with no ordering of its own, and this look has to see
		// everything the peer did before it went. Pairs with the release its last reference was dropped
		// with.
		fence(Ordering::Acquire);
		self.head_shape()
	}
}

// Why `recv_identified` did not take the message. The message is still there to be taken, which is
// what makes the answer worth carrying at all.
//
// `TooLarge` AND `TooManyCaps` USED TO CARRY THE SIZE THE HEAD OF THE QUEUE NEEDS, "so a caller can
// size a second attempt". The one caller is `sys_channel_recv`, which matches both with `_` and
// answers `ERR_INVALID` - so the size was measured on every refusal and discarded. Handing it back
// needs a syscall that can return a size alongside an error, which is an ABI change and not this.
pub enum RecvRefusal {
	TooLarge,
	TooManyCaps,
	// The message the caller inspected is no longer at the head: another receiver on this endpoint
	// took it. Nothing is wrong and nothing was destroyed - look again.
	Superseded,
	Gone(ChannelError),
}

impl_kernel_object!(Channel, Channel);

impl Drop for Channel {
	fn drop(&mut self) {
		// Refund the sender's queued-bytes charge for every message left undelivered
		// in this endpoint's inbox. Drain under the lock, then refund (the refund
		// touches Domain counters, not this inbox).
		// NO VECTOR AT ALL. This collected the inbox into one - an infallible allocation sized by
		// whatever the peer had queued, on every channel close - to avoid holding the lock across
		// the refund. Popping one at a time and releasing the lock between does the same thing and
		// allocates nothing.
		loop {
			let next = self.inbox.lock().pop_front();
			let Some(mut msg) = next else { break };
			msg.take_queue_charge();
		}
		// This endpoint is closing; wake any thread blocked waiting on the peer so
		// its recv/wait observes the now-closed channel.
		if let Some(peer) = self.peer() {
			sched::wake_object(peer.header.koid());
		}
	}
}

#[cfg(test)]
mod tests;

// AN ALLOCATION THAT FAILS AT THE PHASE IT REALLY FAILS AT, ARMED ON PURPOSE.
//
// `inbox.try_reserve(1)` in `send_inner` is this kernel's answer to a short heap on the busiest
// syscall path there is, and nothing could reach it: seeing the branch means exhausting the
// machine's heap, and a test that has exhausted the heap cannot then assert anything about what the
// refusal left behind - which is the half that matters, because a send that fails here has already
// taken every capability out of the caller's table.
//
// So the branch is ARMED rather than simulated. It is the same branch and the same return; what the
// switch decides is whether it is taken. Present only in the test configuration, and the production
// build compiles the constant-false arm away.
#[cfg(test)]
static REFUSE_ENQUEUE_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
pub fn refuse_next_enqueue_allocations(count: usize) {
	REFUSE_ENQUEUE_ALLOCATIONS.store(count, Ordering::SeqCst);
}

#[cfg(test)]
fn enqueue_allocation_refused() -> bool {
	REFUSE_ENQUEUE_ALLOCATIONS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok()
}

#[cfg(not(test))]
fn enqueue_allocation_refused() -> bool {
	false
}

// WHAT ANOTHER THREAD CAN DO IN THE GAPS OF A RECEIVE, DONE THERE ON PURPOSE.
//
// A receive looks at the inbox, lets go of the lock and looks at the peer, and the defect
// `confirmed_head_after_close` closes lives in between. Two threads meet there once in a long while
// and a test cannot wait for it, so a test arms what the other thread would do and the receive runs
// it at the named point, with the inbox unlocked - the same operations on the same endpoint, in the
// one order that matters. The production build compiles the calls away.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RacePoint {
	// `peek_identified` found the inbox empty and has not looked at the peer yet.
	PeekFoundNothing,
	// `recv_identified` found the inbox empty - the head its caller inspected is gone - and has not
	// looked at the peer yet.
	TakeFoundNothing,
	// A receive inspected the head and reserved for it, and has not taken it yet.
	BeforeTake,
}

#[cfg(test)]
struct ArmedRace {
	channel: u64,
	point: RacePoint,
	run: alloc::boxed::Box<dyn FnOnce() + Send>,
}

#[cfg(test)]
static ARMED_RACES: SpinLock<Vec<ArmedRace>> = SpinLock::new(Vec::new());
// How many are armed, so a receive that no test is interested in costs one load and not a lock shared by every core.
#[cfg(test)]
static ARMED_RACE_COUNT: AtomicUsize = AtomicUsize::new(0);

// Run `run` once, the next time a receive on `channel` reaches `point`.
#[cfg(test)]
pub fn arm_race(channel: &Channel, point: RacePoint, run: impl FnOnce() + Send + 'static) {
	// ALLOC-OK: a test's own call, in a function no other build contains.
	ARMED_RACES.lock().push(ArmedRace { channel: channel.header.koid(), point, run: alloc::boxed::Box::new(run) });
	ARMED_RACE_COUNT.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
pub fn at_race_point(channel: &Channel, point: RacePoint) {
	if ARMED_RACE_COUNT.load(Ordering::SeqCst) == 0 {
		return;
	}
	let armed = {
		let mut races = ARMED_RACES.lock();
		races.iter().position(|race| race.channel == channel.header.koid() && race.point == point).map(|at| races.remove(at))
	};
	if let Some(race) = armed {
		ARMED_RACE_COUNT.fetch_sub(1, Ordering::SeqCst);
		(race.run)();
	}
}

#[cfg(not(test))]
pub fn at_race_point(_channel: &Channel, _point: RacePoint) {}
