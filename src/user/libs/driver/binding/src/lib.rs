#![no_std]

// WHERE A BINDING IS, AND WHY IT GOT THERE.
//
// A state and a reason are not alternatives - "quarantined" and "the teardown did not confirm" are
// two halves of one answer - so the record carries both, and the transitions between states are a
// TABLE rather than whatever each call site decided. A graph with a hole in it is one that gets
// closed by whoever hits the hole first.
//
// DEFINED HERE rather than where it is finally rendered, because five milestones would otherwise
// each invent their own numbers and strings for the same thing.

use driver_protocol::DriverFailureCode;

// The states a device node's binding can be in.
//
// THERE IS NO `Removed`. Nothing rescans, so no removal event exists to enter it, and a state
// nothing can produce is a state every reader has to reason about for nothing.
//
// BOTH OF THE LATER TWO HAVE ARRIVED, each with the milestone that first PRODUCED it:
// `DependencyPending` when a declared requirement first had something to wait for, and `Disabled`
// when an operator first had a way to set it. One enum, in one file, which is what stopped five
// milestones each inventing their own numbers and strings for the same thing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BindingState {
	// Where a node starts, and what invites a bind. A FAILED bind must never land here: it would be
	// a bind that immediately happens again with nothing recorded about why the last one did not
	// work.
	Unbound,
	// A declared requirement is not published yet. A STATE, NOT A FAILURE: a machine without a NIC
	// is a machine, not a broken image, and a node here is waiting rather than broken.
	//
	// There is no edge back to `Unbound`. A node waiting for a provider that then goes away is
	// waiting HARDER, not waiting less - and `Unbound` invites an immediate bind that would fail for
	// the reason the node is already recording.
	DependencyPending,
	// An operator turned it off. NOT `Unbound`, which is where a node STARTS and what invites a
	// rebind - a disabled device that read as unbound would be bound again by the next thing that
	// looked at it, which is the opposite of what was asked for.
	Disabled,
	// The transaction is open: a driver has been selected and resources are being assembled.
	Binding,
	// The driver said `READY` with the current generation.
	Online,
	// There is a device to quieten. The only way out is through the teardown.
	Stopping,
	// Waiting to try again, with attempts left.
	Backoff,
	// Not bound, and not going to be without something changing. Carries the cause.
	Failed,
	// The teardown could not be CONFIRMED. Terminal for the boot: the device's frames, vectors and
	// grants stay charged and out of circulation, because the alternative is handing back memory a
	// device may still be writing to.
	Quarantined,
	// THE DEVICE IS GONE FROM THE BUS AND NOTHING IS OWED.
	//
	// TERMINAL AND REPLUGGABLE ARE NOT A CONTRADICTION, AND THE MODEL HAS TO SAY WHY. The slot
	// outlives the device as a tombstone: `Removed` is terminal FOR THIS BINDING, and only a NEW
	// ARRIVAL on that slot opens another - whose claim mints the next generation, so a message
	// stamped with the old one is refused by arithmetic rather than by anyone remembering.
	//
	// AND IT IS NOT `Quarantined`, WHICH IS THE DISTINCTION THAT MAKES IT WORTH A STATE. A removal
	// whose teardown was CONFIRMED says the device is gone and nothing is owed. One that was not
	// says neither - the frames may still be live under a device that is no longer there to ask -
	// and lands at `Quarantined` like every other unconfirmed teardown. Reaching `Removed` is a
	// claim about the resources, not about the bus.
	//
	// A USB OR SD CHILD DISAPPEARING IS NOT ANY OF THIS: it withdraws a provider and its parent
	// controller stays `Online`.
	Removed,
	// SUSPENDED FOR A SLEEP. NOT A STOP: the binding, its generation, its publications and its consumers'
	// connections survive, and `RESUMED` returns it to `Online`. It is not pinged - supervision pauses for a node
	// that is not `Online` - and its control path stays live to answer `RESUME`.
	Suspended,
}

impl BindingState {
	// A name for the log and for whatever renders this later. Deliberately not `Debug`: these
	// strings are read by people and one of them is a boot line.
	pub fn name(self) -> &'static [u8] {
		match self {
			BindingState::Unbound => b"unbound",
			BindingState::DependencyPending => b"waiting for a dependency",
			BindingState::Disabled => b"disabled by an operator",
			BindingState::Binding => b"binding",
			BindingState::Online => b"online",
			BindingState::Stopping => b"stopping",
			BindingState::Backoff => b"backoff",
			BindingState::Failed => b"failed",
			BindingState::Quarantined => b"quarantined",
			BindingState::Removed => b"removed from the bus",
			BindingState::Suspended => b"suspended for a sleep",
		}
	}

	// THE TABLE, ENFORCED RATHER THAN IMPLIED. Anything not here is refused and logged as a
	// transition that was ATTEMPTED, because a state machine that silently ignores an illegal event
	// is one nobody can debug.
	//
	// | from | to | on |
	// | `Unbound` | `Failed` | nothing could be attempted: no artifact on the volume, or one that does not speak this protocol |
	// | `Unbound` | `Binding` | a driver is selected and the transaction opens |
	// | `Binding` | `Online` | `READY` arrives with the current generation |
	// | `Binding` | `Backoff` | the transaction failed BEFORE the claim was taken, attempts left |
	// | `Binding` | `Failed` | the same, for a reason retrying cannot change OR the budget is spent |
	// | `Binding` | `Stopping` | the transaction failed AFTER the claim was taken |
	// | `Online` | `Stopping` | the driver exited |
	// | `Stopping` | `Backoff` | teardown confirmed, attempts left |
	// | `Stopping` | `Failed` | teardown confirmed, and retrying cannot help OR the budget is spent |
	// | `Stopping` | `Quarantined` | teardown NOT confirmed - the device may still be live |
	// | `Backoff` | `Binding` | the delay expired |
	// | `Backoff` | `Failed` | the absolute TIME budget expired |
	// | `Failed` | `Binding` | an operator retry |
	// | `Quarantined` | - | terminal for the boot |
	// | `Online` | `Suspended` | `SUSPENDED` arrives with the current generation |
	// | `Suspended` | `Online` | `RESUMED` says the device came back |
	// | `Suspended` | `Stopping` | the driver exited, a stop came during the sleep, or the device did not come back |
	// Whether a TERMINAL HANDSHAKE FRAME - `READY` or `FAILED` - may still be acted on.
	//
	// The handshake ends in exactly one of the two, and a second is refused. That rule lived at one
	// of its two call sites and only by accident: `READY` was refused because `Online -> Online` is
	// not an edge in the table above, while `FAILED` computed a failure cause and tore the binding
	// down from wherever it was - so `READY` followed by `FAILED` on one generation dismantled a
	// binding that had come up, which is the opposite of refusing a second terminal frame.
	//
	// `Binding` is the whole of it because `Binding -> Online` is the only edge into `Online`: a
	// handshake that can still end is one that has not ended. A driver that dies AFTER coming up is
	// a different fact with its own events - the channel closing, the watchdog going unanswered, the
	// process exiting - and none of them is a frame the driver sent about its handshake.
	pub fn accepts_terminal_frame(self) -> bool {
		matches!(self, BindingState::Binding)
	}

	pub fn may_move_to(self, to: BindingState) -> bool {
		matches!(
			(self, to),
			(BindingState::Unbound, BindingState::Binding)
				// A FAILURE THAT HAPPENS BEFORE ANY ATTEMPT IS STILL THIS NODE'S FAILURE.
				//
				// The table had `Failed` reachable only from `Binding`, `Stopping` and `Backoff` -
				// from a driver that RAN - and two permanent pre-bind failures are neither: every
				// candidate artifact missing from the volume, and an artifact that does not declare
				// this build's driver protocol, which is refused BEFORE the claim precisely so a
				// device is never handed to it. Both were recorded by attempting this transition and
				// discarding the refusal, so the served record stayed `Unbound` with no cause and an
				// operator could not tell a packaging fault from a device nothing had tried.
				//
				// From `DependencyPending` too: a node that has just learnt its requirements are
				// satisfied is still in that state when the artifact is read and its protocol note
				// checked.
				| (BindingState::Unbound, BindingState::Failed)
				| (BindingState::DependencyPending, BindingState::Failed)
				| (BindingState::Binding, BindingState::Online)
				| (BindingState::Binding, BindingState::Backoff)
				| (BindingState::Binding, BindingState::Failed)
				| (BindingState::Binding, BindingState::Stopping)
				| (BindingState::Online, BindingState::Stopping)
				// THE SLEEP'S EDGES: into `Suspended` only from `Online`, out of it to `Online` at a resume and to
				// `Stopping` for everything that ends a binding - a driver that exited, a device that did not come back.
				| (BindingState::Online, BindingState::Suspended)
				| (BindingState::Suspended, BindingState::Online)
				| (BindingState::Suspended, BindingState::Stopping)
				| (BindingState::Stopping, BindingState::Backoff)
				| (BindingState::Stopping, BindingState::Failed)
				| (BindingState::Stopping, BindingState::Quarantined)
				// THE REMOVAL EDGE, AND IT COMES ONLY FROM `Stopping`. A device that leaves the bus is
				// stopped first - the item's own words are "coordinate safe driver stop before
				// resource removal" - so there is no edge from `Online` or `Binding` straight to
				// `Removed`: a binding whose driver was never told to stop has resources nobody has
				// confirmed are free, which is `Quarantined`'s question and not this one's.
				| (BindingState::Stopping, BindingState::Removed)
				// A BIND THAT DISCOVERS THE DEVICE IS ALREADY QUARANTINED ADOPTS THAT, rather than
				// inventing a failure of its own.
				//
				// `observe_claim` reads the kernel's claim snapshot AFTER the node has entered
				// `Binding`, and `CLAIM_STATE_QUARANTINED` is a terminal fact about the DEVICE - some
				// earlier holder's teardown was never confirmed and nothing will claim it again this
				// boot. Without this edge the move was refused in silence and the node then reported
				// `Failed`/`teardown-unconfirmed`, which says this attempt tore something down badly.
				// It did not: it took no claim at all. The state a reader needs is the device's.
				| (BindingState::Binding, BindingState::Quarantined)
				| (BindingState::Backoff, BindingState::Binding)
				| (BindingState::Backoff, BindingState::Failed)
				| (BindingState::Failed, BindingState::Binding)
				// The dependency edges. A node enters this state from wherever it learns a declared
				// requirement is missing, and leaves it only for a bind - when EVERY requirement is
				// published, not the first, which would start a bind that fails on the second.
				| (BindingState::Unbound, BindingState::DependencyPending)
				| (BindingState::DependencyPending, BindingState::Binding)
				| (BindingState::Binding, BindingState::DependencyPending)
				| (BindingState::Backoff, BindingState::DependencyPending)
				| (BindingState::Stopping, BindingState::DependencyPending)
				| (BindingState::Failed, BindingState::DependencyPending)
				// P02M0166's. A disable on a binding that is RUNNING goes through the teardown like
				// any other stop, carrying the stop intent so it does not rebind; one on a binding
				// that is not running has nothing to tear down and lands directly.
				| (BindingState::Binding, BindingState::Disabled)
				| (BindingState::Stopping, BindingState::Disabled)
				| (BindingState::Unbound, BindingState::Disabled)
				| (BindingState::Backoff, BindingState::Disabled)
				| (BindingState::Failed, BindingState::Disabled)
				| (BindingState::DependencyPending, BindingState::Disabled)
				// And back. `enable` is the only way out, and it goes to `Unbound` because that is
				// what invites the bind an enable is asking for.
				| (BindingState::Disabled, BindingState::Unbound)
		)
	}
}

// WHY A NODE IS IN `Stopping`, which is what decides where it goes next.
//
// P02M0162's table sends a CONFIRMED teardown on to `Backoff` and then back to `Binding` - which is
// right for a driver that died and exactly wrong for one that was asked to stop: the operator stops
// it and it starts again. The intent is what `Stopping` resolves against, and there are four.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum StopIntent {
	// It crashed, exited, or stopped answering. The ordinary path, and the default.
	#[default]
	Fault,
	// A provider it declared in `requires` went away.
	DependencyLost,
	// An operator disabled it. Where it lands is P02M0166's `Disabled`.
	OperatorDisable,
	// The DEVICE went away: a slot said so, and the driver is being stopped so its resources can be
	// released before they are removed underneath it. Distinct from `Fault` because a fault leaves a
	// device to try again on and this does not - there is nothing left to bind.
	DeviceRemoved,
	// The DEVICE reported a fatal error and is still in the machine. Distinct from `DeviceRemoved`
	// because there is something left to bind to and it must not be bound to, and distinct from
	// `Fault` because a retry would bind the same broken device again - so this one lands at
	// `Quarantined` whether the teardown is confirmed or not, which is the only intent that does.
	DeviceFaulted,
	// The machine is going down. No further state is entered at all - the manager is going away, so
	// there is no next binding to describe.
	Shutdown,
}

impl StopIntent {
	// Where a CONFIRMED teardown under this intent lands, or None for one that describes no next
	// state because nothing will read it.
	//
	// AN UNCONFIRMED TEARDOWN IS NOT HERE, and that is the point: it ends at `Quarantined` whatever
	// the intent was, because what is unknown is whether the device is still live and no intent
	// changes that.
	pub fn confirmed_lands_at(self, attempts_left: bool) -> Option<BindingState> {
		match self {
			StopIntent::Fault => Some(if attempts_left { BindingState::Backoff } else { BindingState::Failed }),
			StopIntent::DependencyLost => Some(BindingState::DependencyPending),
			StopIntent::OperatorDisable => Some(BindingState::Disabled),
			// NO ATTEMPTS ARE LEFT WHEN THE DEVICE IS GONE, whatever the budget says: a retry needs
			// something to bind to. `attempts_left` is not read here for that reason.
			StopIntent::DeviceRemoved => Some(BindingState::Removed),
			// A CONFIRMED TEARDOWN OF A FAULTED DEVICE STILL LANDS AT `Quarantined`, which is what
			// makes this intent different from every other one here. A confirmation says the DRIVER
			// released its resources; it says nothing about the device, and the device is the thing
			// that stopped being described by anything. Landing it at `Failed` would let a retry bind
			// the same broken function, and landing it at `Removed` would say it is gone.
			StopIntent::DeviceFaulted => Some(BindingState::Quarantined),
			StopIntent::Shutdown => None,
		}
	}

	pub fn name(self) -> &'static [u8] {
		match self {
			StopIntent::Fault => b"a fault",
			StopIntent::DependencyLost => b"a dependency it declared went away",
			StopIntent::OperatorDisable => b"an operator disabled it",
			StopIntent::DeviceRemoved => b"the device was removed from the bus",
			StopIntent::DeviceFaulted => b"the device reported a fatal error",
			StopIntent::Shutdown => b"the machine is going down",
		}
	}
}

// WHAT AN OPERATOR'S DISABLE DOES TO A NODE.
//
// The state alone cannot answer it, which is why this takes two more facts. `Binding` spans both
// sides of the claim - before it, the transaction holds nothing and the record can simply say
// `Disabled`; after it, there is a live process and a claimed device, and relabelling the record
// would leave both attached to a node reported disabled. And a teardown that is ALREADY under way is
// the one that completes: a second disable replaces where it lands rather than starting another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DisableAction {
	// A teardown is in flight. Replace its intent and its landing; start nothing.
	RelandTheTeardown,
	// The binding holds the device. It goes through the teardown like any other stop.
	StopTheBinding,
	// Nothing is held, so there is nothing to give back and the record moves straight there.
	RecordItDirectly,
}

pub fn disable_action(state: BindingState, holds_the_device: bool, teardown_in_flight: bool) -> DisableAction {
	if teardown_in_flight || state == BindingState::Stopping {
		return DisableAction::RelandTheTeardown;
	}
	match state {
		BindingState::Online => DisableAction::StopTheBinding,
		// The half of `Binding` the table's two rows are about: `Binding -> Disabled` before the
		// claim, `Binding -> Stopping` after it.
		BindingState::Binding if holds_the_device => DisableAction::StopTheBinding,
		_ => DisableAction::RecordItDirectly,
	}
}

// WHETHER A SHUTDOWN HAS TO ASK THIS NODE TO STOP.
//
// The same question `disable_action` answers, with the same trap and one fewer outcome: there is no
// state to land in, because the manager is going away. `stop_all` asked only whether the record was
// `Online`, and `Binding` past `begin_bind`'s commit is a live process holding a claimed device -
// the standing loop starts one on every crash recovery and then returns to the central wait, where
// a shutdown arrives like any other message. Such a node was skipped in silence: no `STOP`, no
// bounded wait for an answer, no forced teardown - and the manager acknowledged the shutdown and
// exited leaving the driver running on a device nothing would take back this boot.
//
// AND `Stopping` IS NOT THE SAME AS "ITS TEARDOWN HAS TAKEN THE BINDING" (corrected 2026-09-04).
// The first version of this excluded `Stopping` on the reasoning that `advance` takes the binding out
// of the node when it starts a teardown - true of the FAULT path, and false of the one that matters
// here. A planned stop does not go through `advance` at all to begin with: `begin_operator_stop` and
// `begin_dependency_stop` move the record to `Stopping`, send `STOP` and BORROW the binding, leaving
// it installed while they wait for the answer. A shutdown arriving in that window skipped the node,
// and the manager acknowledged and exited with the driver still running on a device it still holds -
// the same hole the first correction was written to close, reached through the planned path instead
// of the unplanned one. The test that came with it asserted the false premise, which is how it
// survived a round.
//
// So the question is the HANDLE and the state answers only what to DO about it - see `ShutdownStep`.
// A teardown genuinely in flight has taken the binding, so it answers `false` by the same rule
// rather than needing one of its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShutdownStep {
	// Nothing is held. Skip it.
	Nothing,
	// It is running and has not been asked to stop: withdraw, enter the teardown, send `STOP`.
	AskItToStop,
	// A stop has already been sent and its answer has not arrived. Do NOT send a second `STOP` - a
	// duplicate frame is one the protocol says changes nothing - but WAIT for the one outstanding
	// and force it at the deadline like any other, which is the half that was missing.
	WaitForTheStopAlreadySent,
	// The binding is gone and its TEARDOWN is still running: the process has not been seen to exit,
	// or the claim has not settled, or neither. Nothing to ask and nothing to force - what is owed
	// is the WAIT, because until both confirmations arrive nobody can say whether the device came
	// back `Free` or has to be quarantined, and a shutdown that exits first has answered a question
	// it never asked (added 2026-09-04).
	WaitForTheTeardownToSettle,
}

pub fn shutdown_step(state: BindingState, holds_the_device: bool, teardown_in_flight: bool) -> ShutdownStep {
	if !holds_the_device {
		// A TEARDOWN IN FLIGHT IS NOT NOTHING, WHICH IS WHAT THIS USED TO ANSWER. `advance` takes
		// the binding out of the node when it starts one, so such a node holds no device and was
		// skipped - and the outcome M3 asks a shutdown to classify is precisely what that teardown
		// is about to produce.
		return if teardown_in_flight { ShutdownStep::WaitForTheTeardownToSettle } else { ShutdownStep::Nothing };
	}
	match state {
		// A SUSPENDED DRIVER IS ASKED TOO: its control path stays live through the sleep, for `RESUME` and for this.
		BindingState::Online | BindingState::Binding | BindingState::Suspended => ShutdownStep::AskItToStop,
		BindingState::Stopping => ShutdownStep::WaitForTheStopAlreadySent,
		_ => ShutdownStep::Nothing,
	}
}

// Whether a shutdown has anything to do with this node at all.
pub fn shutdown_stops(state: BindingState, holds_the_device: bool, teardown_in_flight: bool) -> bool {
	shutdown_step(state, holds_the_device, teardown_in_flight) != ShutdownStep::Nothing
}

// WHERE THE CANDIDATE CURSOR GOES WHEN AN ATTEMPT ENDS.
//
// The rule that makes an operator's `select` mean "at the next bind" rather than "at some bind":
// while a selection is pending the cursor is left where the operator put it, and every other ending
// advances past whatever ran. `begin_bind` clears the flag when an attempt actually starts from that
// entry, so exactly one bind starts there and a selected candidate that then fails advances like any
// other - which is what stops a selection holding the node in a loop on one entry.
//
// `ran` is the entry the attempt that just ended was on, which is not always the cursor: a `select`
// during a binding moves the cursor while an earlier entry is still running.
//
// Its own function so a test can drive it (2026-09-03). It lived inline in DeviceManager, in a
// `no_std` binary no host test can run, and the property the definition of done asks for - a live
// selection surviving until the next bind - was only ever asserted by reading it. The comparison it
// replaced was wrong for two of the three cases an operator can ask for.
pub fn cursor_after_an_attempt(ran: usize, cursor: usize, selection_pending: bool) -> usize {
	if selection_pending {
		return cursor;
	}
	if cursor <= ran { ran + 1 } else { cursor }
}

// WHOSE ACCOUNT ONE BIND IS ON, which is what decides whether anything is charged for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Admission {
	// The restart policy's: counted when it is admitted and given back when nothing was claimed.
	Automatic,
	// A SLEEP'S. A device that lost its state with the machine's power is not a fault, and a driver that sets one up
	// again only by a bind answers so after EVERY such sleep - charged to the policy, the third S3 of a boot left the
	// device failed for the rest of it. One rebind and no more: what comes after it is counted as any attempt.
	FreeRebind,
	// The one an operator asked for.
	Operator,
}

// WHOSE ACCOUNT THE NEXT BIND OF A NODE IS ON, or None where none of the three has one left.
//
// `operator` is None outside an operator's attempt, and then whether that attempt is still unclaimed: its chain is that
// one bind and nothing automatic follows it. `free_rebind` is a sleep's, still unclaimed, and is not asked about the
// count at all. `within_limit` is what the policy says about the attempts it has spent.
pub fn admission(operator: Option<bool>, free_rebind: bool, within_limit: bool) -> Option<Admission> {
	match operator {
		Some(unclaimed) => unclaimed.then_some(Admission::Operator),
		None if free_rebind => Some(Admission::FreeRebind),
		None => within_limit.then_some(Admission::Automatic),
	}
}

// WHETHER THAT BIND STARTS NOW. The count is one question and the time is another, and a bind needs both: `deadline` ends
// the chain this one would be in (0 for none) and `reserve` is what is kept of it for giving the device back.
pub fn admit_attempt(admission: Option<Admission>, now: u64, deadline: u64, reserve: u64) -> Option<Admission> {
	admission.filter(|_| deadline == 0 || now < deadline.saturating_sub(reserve))
}

// WHETHER A WINDOW HAS CLOSED, on the EVIDENCE a supervisor has that nothing came inside it. A deadline of 0 is no window.
//
// A DEADLINE IS ABOUT SILENCE, and a clock past it proves none: the answer may be waiting unread while its reader was
// busy elsewhere. Two things do prove it, and each has a tick that can be compared with the deadline.
//
//   - A POLL THAT FOUND NOTHING, by the clock read BEFORE it: everything queued up to that tick would have been found.
//   - THE FIRST FRAME STAMPED AT OR PAST THE DEADLINE, by its stamp: a channel is read in the order it was written, so
//     nothing earlier is left behind it - whatever that frame says.
//
// `evidence` is one of those two and never the time it happens to be. The boundary itself is late, for every window.
pub fn window_closed(deadline: u64, evidence: u64) -> bool {
	deadline != 0 && evidence >= deadline
}

// WHETHER AN ANSWER THAT ARRIVED AT `arrived` ANSWERS A QUESTION PUT AT `asked`, inside the window that closes at
// `deadline`.
//
// `asked` is the tick read just before the send that was DELIVERED, and None where none was: a frame already on its way
// when the question went, or one with no question in front of it at all, answers nothing however well it reads. The tick
// of the question itself is inside - a driver can answer in the tick it was asked in.
pub fn answers_in_time(asked: Option<u64>, deadline: u64, arrived: u64) -> bool {
	asked.is_some_and(|asked| asked <= arrived) && arrived < deadline
}

pub fn handshake_expired(state: BindingState, deadline: u64, evidence: u64) -> bool {
	state == BindingState::Binding && window_closed(deadline, evidence)
}

// WHY A BINDING IS NOT UP.
//
// EVERY VARIANT ANSWERS WHETHER IT IS RETRYABLE, in one place. A flag some variants leave unset is a
// flag each call site guesses at, and the table's `Binding -> Backoff` versus `Binding -> Failed`
// reads this rather than deciding again.
//
// The driver-reported one CARRIES the driver's code rather than flattening it away: "the driver said
// it failed" without saying what it said is a cause that explains nothing - and the retryability
// comes from the driver's own closed set, which is the only party that can honestly answer it about
// itself.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
	// The registry names a driver the image does not contain.
	DriverMissing,
	// Its ELF note declares a protocol version this build does not implement.
	ProtocolMismatch,
	// Somebody else holds the device. NOT retryable: waiting changes nothing this milestone
	// controls.
	ClaimRefused,
	// The driver's DMA policy demands translation on a machine that is not enforcing it.
	IommuRequired,
	// A quota or an allocation refused.
	ResourceExhausted,
	// The process could not be started. RETRYABLE: usually a transient shortage.
	SpawnFailed,
	// The driver was sent `BIND` and never reached a terminal frame inside the window.
	HandshakeTimeout,
	// It exited without saying anything.
	DriverExited,
	// IT WAS ASKED TO STOP AND IT DID - which is not a failure, and is here because the teardown path
	// carries a cause and a planned stop needs one that is TRUE (added 2026-09-01).
	//
	// The planned stop used to travel as `DriverExited`, with a comment saying the cause "only
	// travels so the shared teardown path has one to carry". It travelled further than that: the
	// shared path captures an incident, reports it and PERSISTS it, and `DriverExited` renders as
	// "it exited without saying anything" - about a driver that had said exactly what it was asked
	// to say. M3 requires a planned stop not to be classified as a crash, and an operator reading the
	// stored incident row saw one.
	//
	// NOT RETRYABLE, and that is the point rather than an omission: a driver that stopped because it
	// was told to is not a driver to bring back automatically. What brings it back is the operator
	// verb or the dependency that returns, both of which ask for a bind on their own.
	Stopped,
	// It came up and then stopped answering its control path. RETRYABLE: nothing about a driver
	// going quiet says the device is unusable.
	//
	// A DIFFERENT CAUSE FROM `handshake-timeout`, which is a driver that never answered AT ALL. The
	// two were one cause until this milestone had to render them, and a reader cannot act on "it did
	// not answer" without knowing whether it had ever been up.
	Hung,
	// It said `FAILED`, and this is what it said.
	DriverReported(DriverFailureCode),
	// The release did not confirm. NOT IN EITHER COLUMN: it never reaches the question, because it
	// ends at `Quarantined`.
	TeardownUnconfirmed,
	// A CONNECTION THE DEVICE'S FIRMWARE NAMES CANNOT BE GRANTED: a ten-bit I2C address, an SPI device, a line the
	// ACPI service holds for the firmware's own `_AEI` events, a connection joined to no controller. NOT RETRYABLE:
	// the firmware says the same thing next time.
	ConnectionRefused,
}

impl FailureCause {
	pub fn retryable(self) -> bool {
		match self {
			FailureCause::HandshakeTimeout | FailureCause::DriverExited | FailureCause::SpawnFailed | FailureCause::Hung => true,
			FailureCause::DriverReported(code) => code.retryable(),
			FailureCause::DriverMissing | FailureCause::ProtocolMismatch | FailureCause::ClaimRefused | FailureCause::IommuRequired | FailureCause::ResourceExhausted | FailureCause::ConnectionRefused => false,
			// A stop that was ASKED FOR is not a thing to retry. See the variant.
			FailureCause::Stopped => false,
			// Asked and answered `false` so the match is total, but the state machine never gets
			// here: this cause ends at `Quarantined`, which has no edge out.
			FailureCause::TeardownUnconfirmed => false,
		}
	}

	pub fn name(self) -> &'static [u8] {
		match self {
			FailureCause::DriverMissing => b"driver-missing",
			FailureCause::ProtocolMismatch => b"protocol-mismatch",
			FailureCause::ClaimRefused => b"claim-refused",
			FailureCause::IommuRequired => b"iommu-required",
			FailureCause::ResourceExhausted => b"resource-exhausted",
			FailureCause::SpawnFailed => b"spawn-failed",
			FailureCause::HandshakeTimeout => b"handshake-timeout",
			FailureCause::DriverExited => b"driver-exited",
			FailureCause::DriverReported(_) => b"driver-reported-failure",
			FailureCause::Hung => b"hung",
			FailureCause::TeardownUnconfirmed => b"teardown-unconfirmed",
			FailureCause::Stopped => b"stopped",
			FailureCause::ConnectionRefused => b"connection-refused",
		}
	}
}

// One device node's binding record: where it is, why, and which binding this is.
pub struct BindingRecord {
	pub state: BindingState,
	pub failure: Option<FailureCause>,
	// P02M0098's claim generation for the CURRENT binding, or 0 for a node that has never been
	// claimed. Every event carries the generation it is about, and one that does not match is
	// dropped - which is what stops a dying driver from touching its replacement's state.
	pub generation: u64,
	// Actual claimed bind attempts for this node, including operator attempts. The manager keeps
	// the separate automatic budget; this count includes every attempt that obtained a claim.
	pub attempts: u32,
}

impl BindingRecord {
	pub fn new() -> Self {
		Self { state: BindingState::Unbound, failure: None, generation: 0, attempts: 0 }
	}

	// Move, if the table allows it. Answers false for an illegal transition, which the caller LOGS -
	// refusing quietly would be the same defect as ignoring it.
	//
	// A DUPLICATE EVENT CHANGES NOTHING, and that falls out of the table rather than needing a rule:
	// no state has an edge to itself, so a second arrival of the event that already moved the node
	// is refused like any other illegal transition.
	pub fn move_to(&mut self, to: BindingState, failure: Option<FailureCause>) -> bool {
		if !self.state.may_move_to(to) {
			return false;
		}
		self.state = to;
		// The cause is kept while it explains the state and cleared when it stops doing so: a node
		// that is `Online` carrying the reason its LAST attempt failed reads as a node that is
		// broken and running.
		self.failure = match to {
			BindingState::Online | BindingState::Binding => None,
			_ => failure.or(self.failure),
		};
		true
	}

	// RECORD A TERMINAL FAILURE, from wherever the node is.
	//
	// `move_to(Failed, ..)` is the whole of it for a node that is not there yet, and it is not the
	// whole of what production needs (added 2026-09-03). A candidate can be started from `Failed` -
	// an operator retry, or a `select` that moved the cursor - and reach a pre-attempt refusal, and
	// the table has no `Failed -> Failed` edge, deliberately: a state with an edge to itself is a
	// state a duplicate event moves. So the attempt was refused, the refusal was logged, and the
	// node kept the PREVIOUS candidate's cause - which reads as a device that failed for a reason
	// nothing in this attempt found.
	//
	// The state is already right in that case and only the cause is stale, so the cause is restated
	// without a transition. Answers false only where neither is possible - a node that is running,
	// quarantined or operator-disabled - which the caller logs, exactly as it logs a refused move.
	pub fn record_failure(&mut self, cause: FailureCause) -> bool {
		if self.state == BindingState::Failed {
			self.failure = Some(cause);
			return true;
		}
		self.move_to(BindingState::Failed, Some(cause))
	}
}

#[cfg(test)]
mod tests;

// ------------------------------------------------- one ordered queue per device node

// How many events one node may hold before a new one is refused.
//
// A node's events are the frames of one handshake plus its terminal ones, so the bound is the
// protocol's own: at most `MAX_INITIAL_OFFERS` offers, one terminal frame, one exit, one claim
// answer, and a timeout - and a driver that sends more is a driver whose offers are already being
// refused past the bound.
pub const MAX_NODE_EVENTS: usize = driver_protocol::MAX_INITIAL_OFFERS + 4;

// WHAT HAPPENED TO A BINDING, carrying the generation it is about.
//
// The generation is ON the event rather than checked where the frame arrived, because an event may
// be read long after the frame that produced it: the exit of a driver arrives while its binding is
// being torn down, and the next binding's `READY` arrives on the same device afterwards.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BindingEvent {
	// The driver said it is up.
	Ready { generation: u64 },
	// It said it failed, and this is what it said.
	Failed { generation: u64, code: DriverFailureCode },
	// It offered a provider. The handle itself is held elsewhere, unpublished until the bind commits.
	Offered { generation: u64 },
	// Its process ended - however it ended.
	Exited { generation: u64 },
	// Its channel closed with nothing terminal on it.
	Closed { generation: u64 },
	// This attempt spent its share of the boot window.
	TimedOut { generation: u64 },
	// A provider this driver published under `token` is going away. NOT terminal: the driver stays
	// bound and its other publications stay published.
	Withdrawn { generation: u64, token: u16 },
	// A CONSUMER of the provider published under `token` has gone. Not a withdrawal and not
	// terminal: the provider stays published, and what is released is one place against the
	// `consumers` bound its registry entry declares. Without this the count only ever rose, so a
	// provider admitting one consumer was spent by its first client leaving.
	Disconnected { generation: u64, token: u16 },
	// It answered a `PING` with this sequence. Whether that COUNTS is not this event's business:
	// an answer echoing a number nobody asked with is still an answer that arrived, and the reader
	// is what decides it does not reset the watchdog.
	Ponged { generation: u64, sequence: u32 },
	// Its control path stopped answering inside the deadline its registry entry declared.
	Wedged { generation: u64 },
	// It answered a `STOP`: everything it accepted is finished or abandoned and its device is quiet.
	// A PLANNED stop completing, which is a different fact from a channel that simply closed.
	Stopped { generation: u64 },
	// THE CLAIM REACHED A TERMINAL STATE, which is the OTHER half of a teardown.
	//
	// A rollback used to be one call that killed the process, released the device and answered where
	// the node had landed - so `Stopping` was a label the record passed through rather than a state
	// the node was ever IN, the teardown deadline had nothing to apply to, and the manager was inside
	// the release syscall for its whole duration while every other node waited behind it. M4 says the
	// exit and the claim reaching `Free` ARRIVE, separately, on this node's queue: `state` is one of
	// `abi::CLAIM_STATE_*`, and anything that is not `Free` is a device that is not back.
	ClaimSettled { generation: u64, state: u32 },
	// IT ANSWERED A `SUSPEND`: done, done with wake armed, or refused. NOT terminal - a suspended binding keeps its
	// generation, its publications and its consumers' connections.
	Suspended { generation: u64, answer: driver_protocol::Suspended },
	// IT ANSWERED A `RESUME`: back, or a device that did not come back, which is torn down and rebound.
	Resumed { generation: u64, back: bool },
}

impl BindingEvent {
	pub fn generation(self) -> u64 {
		match self {
			BindingEvent::Ready { generation } | BindingEvent::Failed { generation, .. } | BindingEvent::Offered { generation } | BindingEvent::Exited { generation } | BindingEvent::Closed { generation } | BindingEvent::TimedOut { generation } | BindingEvent::Withdrawn { generation, .. } | BindingEvent::Disconnected { generation, .. } | BindingEvent::Ponged { generation, .. } | BindingEvent::Wedged { generation } | BindingEvent::Stopped { generation } | BindingEvent::ClaimSettled { generation, .. } | BindingEvent::Suspended { generation, .. } | BindingEvent::Resumed { generation, .. } => generation,
		}
	}
}

// The normal event path has one decision before any publication or teardown effects.
// Generation filtering remains the queue's job; teardown confirmations are redirected first.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EventDecision {
	Refused,
	Admitted { event: BindingEvent, next_state: Option<BindingState>, cause: Option<FailureCause>, planned_stop: bool },
}

pub fn reduce_event(state: BindingState, event: BindingEvent) -> EventDecision {
	let (next_state, cause, planned_stop) = match event {
		BindingEvent::Ready { .. } => {
			if !state.accepts_terminal_frame() {
				return EventDecision::Refused;
			}
			(Some(BindingState::Online), None, false)
		}
		BindingEvent::Failed { code, .. } => {
			if !state.accepts_terminal_frame() {
				return EventDecision::Refused;
			}
			(Some(BindingState::Stopping), Some(FailureCause::DriverReported(code)), false)
		}
		BindingEvent::TimedOut { .. } => {
			if !state.accepts_terminal_frame() {
				return EventDecision::Refused;
			}
			(Some(BindingState::Stopping), Some(FailureCause::HandshakeTimeout), false)
		}
		BindingEvent::Stopped { .. } => (state.may_move_to(BindingState::Stopping).then_some(BindingState::Stopping), Some(FailureCause::Stopped), true),
		BindingEvent::Exited { .. } | BindingEvent::Closed { .. } => (state.may_move_to(BindingState::Stopping).then_some(BindingState::Stopping), Some(FailureCause::DriverExited), false),
		// A MISSED HEARTBEAT FROM `Online` IS MARKED, NOT A TRANSITION: the driver is left running and still asked, its
		// misses counted (the owner's decision, 2026-09-21 - a tick is not a unit of work, and a port that emulates every
		// instruction misses one-second deadlines while a dozen drivers bind). Raised in any other state - a planned
		// stop past its deadline, a resume nobody answered - it is the teardown a crash takes. The state it was raised
		// in is what tells the two apart, so it is decided here and the manager reads the decision.
		BindingEvent::Wedged { .. } if state == BindingState::Online => (None, None, false),
		BindingEvent::Wedged { .. } => (state.may_move_to(BindingState::Stopping).then_some(BindingState::Stopping), Some(FailureCause::Hung), false),
		BindingEvent::Offered { .. } | BindingEvent::Withdrawn { .. } | BindingEvent::Disconnected { .. } | BindingEvent::Ponged { .. } => (None, None, false),
		BindingEvent::ClaimSettled { .. } => return EventDecision::Refused,
		// THE SLEEP'S ANSWERS, each only in the state its question was asked in. A refusal leaves the binding
		// `Online`: the suspend is what fails, not the driver.
		BindingEvent::Suspended { answer, .. } => {
			if state != BindingState::Online {
				return EventDecision::Refused;
			}
			match answer.outcome {
				driver_protocol::SuspendOutcome::Done | driver_protocol::SuspendOutcome::DoneWakeArmed => (Some(BindingState::Suspended), None, false),
				driver_protocol::SuspendOutcome::Refused(_) => (None, None, false),
			}
		}
		// A DEVICE THAT DID NOT COME BACK is the case a rebind exists for, so it is `device-not-responding`: retryable,
		// and torn down through the route a crash takes.
		BindingEvent::Resumed { back, .. } => {
			if state != BindingState::Suspended {
				return EventDecision::Refused;
			}
			if back { (Some(BindingState::Online), None, false) } else { (Some(BindingState::Stopping), Some(FailureCause::DriverReported(DriverFailureCode::DeviceNotResponding)), false) }
		}
	};
	EventDecision::Admitted { event, next_state, cause, planned_stop }
}

// A DEVICE NODE'S QUEUE, NOT A BINDING'S.
//
// A binding is not the thing that outlives its own events. A queue owned by a binding has nowhere
// to put the events on either side of it, and two consecutive bindings on one device would each
// hold a queue with the interesting moment falling between them.
//
// HERE RATHER THAN IN THE MANAGER, for the reason `BindingState` is here: a ring buffer with a
// generation filter inside a `no_std` binary is one nobody can drive on a host, and "an exit racing
// a restart" is exactly the case that has to be driven rather than reasoned about.
pub struct BindingQueue {
	events: [Option<BindingEvent>; MAX_NODE_EVENTS],
	head: usize,
	count: usize,
}

impl Default for BindingQueue {
	fn default() -> Self {
		Self::new()
	}
}

impl BindingQueue {
	pub const fn new() -> Self {
		Self { events: [None; MAX_NODE_EVENTS], head: 0, count: 0 }
	}

	pub fn len(&self) -> usize {
		self.count
	}

	pub fn is_empty(&self) -> bool {
		self.count == 0
	}

	// How many more events fit. Read BEFORE a frame is taken off its channel: a frame whose event the queue then refuses
	// is an answer nobody has any more.
	pub fn room(&self) -> usize {
		MAX_NODE_EVENTS - self.count
	}

	// Append one event. A full queue REFUSES the new one rather than dropping the oldest: the oldest
	// is the one whose ordering matters - an exit before a `READY` is a different story from an exit
	// after it - and a queue that silently forgets its front is a queue that reorders.
	pub fn push(&mut self, event: BindingEvent) -> bool {
		if self.count == MAX_NODE_EVENTS {
			return false;
		}
		let at = (self.head + self.count) % MAX_NODE_EVENTS;
		self.events[at] = Some(event);
		self.count += 1;
		true
	}

	// Take the oldest event that is about `generation`, dropping anything that is not.
	//
	// `generation` of 0 means the node holds no binding, and then nothing in the queue can be about
	// anything - so the queue drains and answers None. That is the state a node is in between a
	// teardown and the next attempt, and it is where a dying driver's last events land.
	//
	// STALE EVENTS ARE DROPPED HERE AND NOWHERE ELSE, so every reader gets the same answer to "is
	// this about the binding I am holding".
	pub fn pop(&mut self, generation: u64) -> Option<BindingEvent> {
		while self.count > 0 {
			let event = self.events[self.head].take();
			self.head = (self.head + 1) % MAX_NODE_EVENTS;
			self.count -= 1;
			let event = event?;
			if generation == 0 || event.generation() != generation {
				continue;
			}
			return Some(event);
		}
		None
	}
}

// ------------------------------------------------------- what a binding IS about

// A FUNCTION'S CANONICAL IDENTITY, paired with the generation of the binding it names.
//
// The BDF is the identity: the ABI has no PCI domain and all three implementations are
// single-segment, so bus/device/function names a function on this machine and nothing else does.
//
// THE ROW NUMBER IS NOT PART OF IT. P02M0098's `ClaimKey { device_index, generation }` addresses the
// same binding by the kernel's row number, and two identities for one thing with no stated way
// between them is how a revocation ends up unable to find what it is revoking. The answer is a
// LOOKUP, not a wider name: a node holds its row number as its own field, absent for a function the
// kernel's resolver never gave a row. A name that grows a field for every table that wants to find
// it is not a name.
//
// THE GENERATION IS LOAD-BEARING FROM THE FIRST CRASH-RESTART, not from some future hotplug. A node
// rebound after its driver died keeps its BDF and takes a NEW claim, and P02M0098 gives that claim a
// new generation - so a message stamped with the previous one is refused by arithmetic rather than
// by anyone remembering to check.
//
// A DEVICE THE FIRMWARE DESCRIBES HAS NO BUS ADDRESS, so a binding names one of two kinds of device: a PCI
// function by bus/device/function, or a PLATFORM device by the kernel's platform number - its row, which a
// platform device keeps for the boot as a function keeps its address. `platform` is that number, and None
// for a function. Without it a platform row read as function 00:00.0 - the host bridge on every PC.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct BindingId {
	pub bus: u8,
	pub dev: u8,
	pub func: u8,
	pub platform: Option<u32>,
	pub generation: u64,
}

impl BindingId {
	// A PCI function's binding.
	pub const fn new(bus: u8, dev: u8, func: u8, generation: u64) -> Self {
		Self { bus, dev, func, platform: None, generation }
	}

	// A platform device's binding, by the kernel's platform number.
	pub const fn platform(number: u32, generation: u64) -> Self {
		Self { bus: 0, dev: 0, func: 0, platform: Some(number), generation }
	}

	// Whether this names the same FUNCTION as `other`, whatever binding either is about.
	//
	// The question a rebind asks: "is this the device I was driving", which is about the location
	// and not about the binding. `==` answers the other question - "is this the same binding" - and
	// the two must not be one operator, because a rebind that compared whole identities would
	// conclude a device it just rebound is a different device. A platform device is the same device
	// by its number, and never the same device as any function.
	pub fn same_function(self, other: BindingId) -> bool {
		self.platform == other.platform && self.bus == other.bus && self.dev == other.dev && self.func == other.func
	}

	// The same function, one binding later.
	pub fn rebound(self, generation: u64) -> Self {
		Self { generation, ..self }
	}
}

// ------------------------------------------------------- which device holds the system volume

// WHERE THE SYSTEM VOLUME IS, which is a fact about ONE DEVICE and not about its driver.
//
// Every driver that can host the system volume binds before there is a volume, and only one of the
// devices they bind holds it. That one refuses every policy verb, because the record of the policy
// would live on the disk it takes away; the others are ordinary devices. The process that serves the
// volume is the one that knows which disk it is, and it says so once.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum SystemRoot {
	// Nobody has said, or what was said names nothing. Every device that could hold the volume is
	// treated as if it did: a refusal costs an operator one verb, and the wrong answer costs the disk.
	#[default]
	Unknown,
	// The device behind the probe the volume is served from. The generation is the binding's that was
	// handed over, and it plays no part in the comparison - see `protects`.
	Disk(BindingId),
	// The volume was built in memory, so no disk holds it.
	Memory,
}

const SYSTEM_ROOT_DISK: u8 = 1;
const SYSTEM_ROOT_MEMORY: u8 = 2;

impl SystemRoot {
	// The tag the message goes under on the manager's control channel.
	pub const TAG: &'static [u8] = b"SYSVOL";

	// The message that names the probe the volume is served from, by its position in the hand-off.
	pub fn disk_message(probe: u32) -> [u8; 11] {
		let mut message = [b'S', b'Y', b'S', b'V', b'O', b'L', SYSTEM_ROOT_DISK, 0, 0, 0, 0];
		message[7..].copy_from_slice(&probe.to_le_bytes());
		message
	}

	// The message that says the volume is in memory.
	pub fn memory_message() -> [u8; 7] {
		[b'S', b'Y', b'S', b'V', b'O', b'L', SYSTEM_ROOT_MEMORY]
	}

	// READ ONE MESSAGE'S BODY, against the identities recorded when the probes were handed over.
	//
	// ONCE. An answer already held stays: which device holds the volume does not change while the
	// volume is mounted, so a second message is a mistake or an attempt to unprotect the first. A body
	// of the wrong length, an unknown variant and an index past the hand-off leave the root unknown.
	pub fn resolve(&mut self, body: &[u8], probes: &[BindingId]) {
		if *self != Self::Unknown {
			return;
		}
		*self = match body {
			[SYSTEM_ROOT_MEMORY] => Self::Memory,
			[SYSTEM_ROOT_DISK, index @ ..] => match <[u8; 4]>::try_from(index).ok().and_then(|index| probes.get(u32::from_le_bytes(index) as usize)) {
				Some(&id) => Self::Disk(id),
				None => Self::Unknown,
			},
			_ => Self::Unknown,
		};
	}

	// WHETHER THE DEVICE `id` REFUSES POLICY. `bootstrap` says its driver binds before the volume.
	//
	// By FUNCTION: a rebind mints a new generation and is still the disk the volume is on.
	pub fn protects(self, bootstrap: bool, id: BindingId) -> bool {
		match self {
			Self::Unknown => bootstrap,
			Self::Disk(holder) => holder.same_function(id),
			Self::Memory => false,
		}
	}
}

// ------------------------------------------------------- what a driver publishes

// A PROVIDER'S IDENTITY, WHICH THE MANAGER ASSIGNS AND A DRIVER NEVER CHOOSES.
//
// Handing one channel to two subscribers is not two connections - it is two consumers competing
// over one reply queue - so a connection is minted per consumer and the catalogue entry is what they
// are minted from. A driver that could choose its own identity could advertise itself as the system
// disk, which is why the manager mints these and the driver only ever sees its own token.
//
// `slot` is the manager's index for this publication and `generation` distinguishes reuse of the
// slot, so an id that named a withdrawn provider cannot silently name its replacement.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct ProviderId {
	pub binding: BindingId,
	pub slot: u16,
	pub generation: u32,
}

impl ProviderId {
	pub const fn new(binding: BindingId, slot: u16, generation: u32) -> Self {
		Self { binding, slot, generation }
	}

	// WHETHER THIS PUBLICATION BELONGS TO THAT BINDING - the same function AND the same generation.
	//
	// A provider published by a binding that is over is not this binding's, however identical the
	// bus address is: `BindingId`'s equality carries the generation, which is what makes a rebind of
	// one device distinguishable from the binding it replaced. The catalogue's withdrawal and the
	// model below both ask this, so what is tested is what runs.
	pub fn belongs_to(self, binding: BindingId) -> bool {
		self.binding == binding
	}
}

// These are the two production derivations: probing sorts a complete slot list, while
// handing off a role selects the lowest remaining address one connection at a time.
pub fn sort_probe_slots<T>(slots: &mut [usize], entries: &[Option<T>], id_of: impl Fn(&T) -> ProviderId) {
	slots.sort_unstable_by_key(|&slot| (entries[slot].as_ref().map(|entry| provider_address(id_of(entry))), slot));
}

// ------------------------------------------------------------------- the kinds nobody opens whole
//
// AN I2C CONTROLLER AND A GPIO CONTROLLER ARE REACHED ONE ADDRESS AND ONE LINE AT A TIME. Their only
// connections are the ones DeviceManager mints with a SCOPED `CONNECT` - for a child binding with its claim,
// and for the ACPI service - so the rules every other kind follows change in three places, written here as
// one pure function each so the arithmetic is host-tested (DeviceManager is a `no_std` binary no host drives):
//
// - THE OFFERED ENDPOINT SERVES NOTHING. An `OFFER` carries exactly one endpoint, and for these kinds it would
//   be an unscoped connection to the whole controller: the driver keeps no end of it, and DeviceManager closes
//   it at publication WITHOUT COUNTING it, so only scoped connections count against `consumers`.
// - THE CATALOGUE'S `open` REFUSES THEM, whatever the connection's scope admits.
// - A SCOPED MINT IS COUNTED against the declared `consumers` and refused past it; each `DISCONNECT` refunds
//   one, exactly as for any other kind.

// Whether `kind` is reached only through scoped connections.
pub fn scoped_only(kind: u16) -> bool {
	kind == driver_protocol::provider::I2C_BUS || kind == driver_protocol::provider::GPIO_LINES
}

// Whether a publication of `kind` keeps the endpoint its offer carried. False for the scoped-only kinds,
// whose offered endpoint is closed at publication and never counted.
pub fn keeps_offered_endpoint(kind: u16) -> bool {
	!scoped_only(kind)
}

// Whether the catalogue's `open` may hand a consumer a connection to `kind`.
pub fn openable(kind: u16) -> bool {
	!scoped_only(kind)
}

// Whether one more SCOPED connection may be minted to a provider of `kind` that has `consumers` connections
// out and whose driver declares it admits `declared`. Only the scoped-only kinds are minted scoped, and each
// one counts.
pub fn admits_scoped(kind: u16, consumers: u16, declared: u16) -> bool {
	scoped_only(kind) && consumers < declared
}

pub fn next_handoff_slot<T>(entries: &[Option<T>], eligible: impl Fn(&T) -> bool, id_of: impl Fn(&T) -> ProviderId) -> Option<usize> {
	let mut best = None;
	for (slot, entry) in entries.iter().enumerate() {
		let Some(entry) = entry.as_ref().filter(|entry| eligible(entry)) else { continue };
		if best.is_none_or(|previous: usize| entries[previous].as_ref().is_some_and(|held| provider_address(id_of(entry)) < provider_address(id_of(held)))) {
			best = Some(slot);
		}
	}
	best
}

// Every PCI function by its address, then every platform device by its number.
fn provider_address(id: ProviderId) -> (bool, u32, u8, u8, u8) {
	(id.binding.platform.is_some(), id.binding.platform.unwrap_or(0), id.binding.bus, id.binding.dev, id.binding.func)
}

// THE WITHDRAWAL ITSELF, over any slot array, so the model and the production catalogue run ONE
// implementation instead of two that agree today.
//
// They used to share only the leaf predicate `ProviderId::belongs_to`: DeviceManager's
// `Catalogue::withdraw_binding` had its own loop, its own handle close and its own subscriber
// announcement, and `Publications::withdraw_binding` had a loop of its own. So the named
// publish/crash/subscribe test drove the model and would have passed unchanged if the production
// loop had stopped selecting correctly - which is the gap M7's race is supposed to close.
//
// What is shared is what CAN be: which slots belong to the binding, that each is emptied exactly
// once, and how many that was. What cannot is the side effect per slot - the production catalogue
// closes a channel handle and announces the withdrawal to subscribers, and the model has neither - so
// that arrives as a closure and is the caller's. Stating the split here is the point: a reader can
// see exactly how much of the decision the host test covers.
pub fn withdraw_slots<T>(slots: &mut [Option<T>], binding: BindingId, id_of: impl Fn(&T) -> ProviderId, mut withdrawn: impl FnMut(T)) -> usize {
	let mut gone = 0;
	for slot in slots.iter_mut() {
		if slot.as_ref().is_some_and(|held| id_of(held).belongs_to(binding)) {
			if let Some(held) = slot.take() {
				withdrawn(held);
			}
			gone += 1;
		}
	}
	gone
}

// THE SAME, AND IT CARRIES WHAT IT REMOVED, so nothing between the removal and the announcement is
// the caller's to get right.
//
// `withdraw_slots` hands each withdrawn item to a closure, and the production catalogue's closure did
// two things: closed the channel and copied the item somewhere the announcement loop could reach.
// The COPY is what went wrong - it collected into a `Vec` whose `try_reserve` failure was survivable,
// so on that path every provider was removed and closed and NOT ONE withdrawal was announced, leaving
// every subscriber holding metadata for providers that no longer exist. The host test could not see
// it: the closure is production code and the model has neither handles nor subscribers.
//
// So the transfer moves in here, where it is driven by a test: `out[..returned]` is exactly the items
// that were emptied, in slot order, one to one. What stays the caller's is the side effect per item -
// closing a channel, announcing to subscribers - which is a syscall and a send, and neither is a
// decision. `out` must be at least as long as `slots`; a shorter one is a caller that cannot receive
// what it is about to remove, so nothing is removed and the answer is `None`.
pub fn withdraw_slots_into<T>(slots: &mut [Option<T>], binding: BindingId, id_of: impl Fn(&T) -> ProviderId, out: &mut [Option<T>]) -> Option<usize> {
	if out.len() < slots.len() {
		return None;
	}
	let mut gone = 0;
	for slot in slots.iter_mut() {
		if slot.as_ref().is_some_and(|held| id_of(held).belongs_to(binding))
			&& let Some(held) = slot.take()
		{
			out[gone] = Some(held);
			gone += 1;
		}
	}
	Some(gone)
}

// WHAT AN OPERATOR'S `retry` MEANS ON A NODE IN THIS STATE, AND WHAT IT DOES TO THE CURSOR.
//
// Both halves lived in DeviceManager - `decide_policy` and `apply_policy` - where no host test can
// reach them, and both are exactly the kind of arithmetic that has been wrong here twice: a retry
// after exhaustion once handed back the WHOLE automatic budget because it subtracted from a counter
// `Step::NextCandidate` had already reset to zero, and a retry once rewound to the registry order
// rather than to the operator's stored choice. Each was found by reading. `select` and the one-shot
// `retry` are required to be under test, and a decision that lives in a binary nobody can drive is
// not.
//
// So the RULES are here and the effects on the node stay there: which states admit a retry, and
// where the cursor and the budget end up when one is granted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RetryVerdict {
	// An attempt has ended without a binding: `Failed`, `Backoff`, or `Unbound` with the candidates
	// exhausted. Exactly one further attempt is opened.
	Grant,
	// OUT OF REACH FOR THIS BOOT. A quarantined node's resources are charged and out of circulation
	// precisely because nothing confirmed the device was quiet, and an operator saying so does not
	// make it so.
	Quarantined,
	// There is a binding in flight, running, stopping, waiting or deliberately off. "Not now, and
	// here is why" - the operator's next move is to look at the state, not to try another verb.
	Busy,
	// The device holds or may hold the system volume, and such a device takes no policy at all - see
	// `SystemRoot::protects`.
	Refused,
}

pub fn decide_retry(state: BindingState, protected: bool) -> RetryVerdict {
	if protected {
		return RetryVerdict::Refused;
	}
	match state {
		BindingState::Quarantined => RetryVerdict::Quarantined,
		BindingState::Failed | BindingState::Backoff | BindingState::Unbound => RetryVerdict::Grant,
		_ => RetryVerdict::Busy,
	}
}

// Where a granted retry leaves the candidate cursor.
//
// REWOUND ONLY WHEN THERE IS NOTHING LEFT TO TRY, and then to the operator's own choice where there is one. A cursor past
// the end is how a node records "every candidate has been tried", and a retry that left it there would ask the loop to
// start nothing at all.
pub fn cursor_for_a_retry(candidate: usize, candidates: usize, preferred: Option<usize>) -> usize {
	if candidate >= candidates { preferred.unwrap_or(0) } else { candidate }
}

// WHICH CANDIDATE AN OPERATOR'S `select` NAMES, or none.
//
// POLICY NARROWS AND NEVER WIDENS: an artifact the registry did not declare for THIS device is
// refused rather than obeyed, which is the whole point of bounding a preference by the candidate
// list. The caller supplies the names in registry order; the answer is the cursor position.
pub fn selected_candidate(names: &[&[u8]], artifact: &[u8]) -> Option<usize> {
	names.iter().position(|name| *name == artifact)
}

// THE TWO EFFECTS AN EMPTIED SLOT OWES, AS A TRAIT, so the ORDER and the COMPLETENESS of them are
// something a test drives rather than something a reader checks.
//
// `withdraw_slots_into` answers WHICH publications a binding's end takes and hands them back; what
// each one then owes is a channel closed and a withdrawal announced. Both of those lived in a loop
// in DeviceManager, where no host test can reach them, and the count comparison beside it catches
// only a loop that stops VISITING - delete the `close` or the `announce` from the body and every
// test in this crate still passes while a consumer is left holding a channel whose server is gone,
// or a subscriber keeps metadata for a publication that no longer exists. That is M7's
// no-stale-provider and no-handle-leak rule, unproved.
//
// So the loop is here and its effects are named. The one order there is: the channel is closed
// BEFORE the announcement, because a consumer told the provider is gone must not then find the
// channel still open and use it. `Closes` is the same shape for the rollback, for the same reason.
pub trait Withdrawn<T> {
	// The channel this publication handed out, given back.
	fn close_channel(&mut self, provider: &T);
	// And everyone watching that kind is told.
	fn announce_gone(&mut self, provider: &T);
}

// Give both effects to every slot the withdrawal emptied, and answer how many got them.
//
// The caller compares that against what `withdraw_slots_into` said it emptied: the two numbers
// disagreeing is a subscriber left holding a provider that is gone.
pub fn apply_withdrawal<T, W: Withdrawn<T>>(taken: &[Option<T>], effects: &mut W) -> usize {
	let mut applied = 0;
	for provider in taken.iter().flatten() {
		effects.close_channel(provider);
		effects.announce_gone(provider);
		applied += 1;
	}
	applied
}

// WHAT A BINDING'S END TAKES WITH IT, AND WHAT A SUBSCRIBER MAY STILL REACH.
//
// The catalogue that answers subscribers lives in DeviceManager, holds channel handles and cannot be
// built on a host - so the RACE M7 names, a driver that publishes and crashes before any consumer
// subscribes, had no test that ran the decision at all. The named case compared two identities and
// said "whatever the catalogue does next", which is the half that was missing.
//
// This is that decision with the handles taken out: which publications a binding's end withdraws,
// and which generation a subscriber arriving afterwards reaches. It shares `belongs_to` with the
// production withdrawal, so the rule is one rule; what it does not carry is the channel bookkeeping,
// and that is stated rather than implied.
pub struct Publications<const N: usize> {
	slots: [Option<(ProviderId, u16)>; N],
}

impl<const N: usize> Default for Publications<N> {
	fn default() -> Self {
		Self::new()
	}
}

impl<const N: usize> Publications<N> {
	pub const fn new() -> Self {
		Self { slots: [None; N] }
	}

	// Record a publication. `None` when there is no room, which a caller must treat as a refusal
	// rather than as a publication nobody can find.
	pub fn publish(&mut self, id: ProviderId, kind: u16) -> Option<usize> {
		let at = self.slots.iter().position(Option::is_none)?;
		self.slots[at] = Some((id, kind));
		Some(at)
	}

	// EVERYTHING THAT BINDING PUBLISHED, GONE. Returns how many were withdrawn.
	//
	// The LOOP is `withdraw_slots` below rather than a second copy of it - see there for why.
	pub fn withdraw_binding(&mut self, binding: BindingId) -> usize {
		withdraw_slots(&mut self.slots, binding, |(id, _)| *id, |_| {})
	}

	// What a subscriber asking for `kind` can reach. `None` is an answer: a consumer that arrives
	// after the only publisher's binding ended must find nothing rather than a provider whose server
	// is gone.
	pub fn reachable(&self, kind: u16) -> Option<ProviderId> {
		self.slots.iter().flatten().find(|(_, published)| *published == kind).map(|(id, _)| *id)
	}

	pub fn live(&self) -> usize {
		self.slots.iter().flatten().count()
	}
}

// ------------------------------------------------------- the incident window

// WHEN ONE BIND-OR-RECOVER ATTEMPT-CHAIN MUST BE OVER.
//
// AN INCIDENT, NOT A NODE AND NOT A BOOT. Measuring from a node's first `BIND` ever would mean a
// driver that ran happily for an hour and then crashed has no budget left to be rebound with; its
// recovery would be `Failed` on arithmetic about a boot that finished long ago.
//
// Here rather than in the manager for the reason the state table is here: the arithmetic below has
// two clamps and an off-by-one between them decides whether a machine recovers, and that is not
// something to reason about inside a `no_std` binary nobody can drive.
pub struct IncidentWindow;

// WHICH CHAIN AN INCIDENT OPENS: a device the boot is bringing up, or the recovery of a binding that had come up.
//
// ONLY THE FIRST COMPETES WITH THE BOOT (2026-11-08). The kernel's recovery ladder reboots a machine whose chain has
// not settled when its window runs out, so a bring-up bounded past that is a bind nothing would see the end of. A
// binding that had come up and has just ended is a device the boot already had, and its recovery's window is its own
// slice wherever it opens - inside the boot window too. The manager opened every incident against the boot's deadline,
// and on riscv64 a suspend to RAM whose resume fell 10 s before that deadline gave the rebinds of the drivers that did
// not come back from it what was left of the boot: under a second each, one a deadline already past at its `BIND`.
// Three were failed with their `READY` waiting in the manager's channel, and the network did not come back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chain {
	BringUp,
	Recovery,
}

impl IncidentWindow {
	// The deadline an incident of `chain` gets: a recovery's is never clamped by the boot's.
	pub fn opened(chain: Chain, window: u64, share: u64, boot_deadline: u64, now: u64) -> u64 {
		IncidentWindow::deadline(window, share, if chain == Chain::Recovery { 0 } else { boot_deadline }, now)
	}

	// The deadline one incident gets, given the boot window's length, the boot's own deadline and
	// the instant the incident opens.
	//
	// `boot_deadline` of 0 means none was published, or the boot's own has already been spent on
	// the first incident - either way nothing clamps this one.
	pub fn deadline(window: u64, share: u64, boot_deadline: u64, now: u64) -> u64 {
		if window == 0 || share == 0 {
			return 0;
		}
		let slice = window / share;
		let own = now.saturating_add(slice);
		// THE CLAMP APPLIES ONLY WHILE THERE IS STILL A BOOT TO OUTLAST. An hour after boot, `own`
		// is far past a boot deadline that expired long ago - and clamping to it would hand the
		// recovery a deadline ALREADY IN THE PAST, which is a budget spent before the work it
		// bounds was asked for.
		if boot_deadline > now && boot_deadline < own { boot_deadline } else { own }
	}

	// Reserve a share of the time this incident actually received. The boot may have clamped its
	// nominal slice: reserving against that larger slice can spend the whole remaining window
	// before a late initial bind even waits for READY.
	pub fn teardown_reserve(deadline: u64, opened: u64, share: u64) -> u64 {
		if share == 0 { 0 } else { deadline.saturating_sub(opened) / share }
	}
}

// ------------------------------------------------------------------ what one bind holds
//
// THE TRANSACTION'S LEDGER, IN THE CRATE WHERE IT CAN BE DRIVEN.
//
// It lived in DeviceManager, which is a `no_std` binary nothing can run on a host - so the one
// property the whole milestone rests on, that a bind either completes or leaves nothing behind, was
// asserted by reading the code. The fault cases M7 names could not be written: no test could
// instantiate the transaction, fail it at the claim, the resource, the spawn or the handshake, and
// then ask what was still held. The audit that found two leaked handles found them by reading too.
//
// So the ledger and the ORDER it gives things back in are here, over a `Closes` the caller supplies.
// DeviceManager's implementation calls the syscalls; the tests' implementation records what was done
// and in what order, which is what makes "closed exactly once, in this order, and nothing left" a
// thing a machine checks.

// The most resources one bind hands over: the device MMIO, an MSI vector, a key sink, the trusted key
// sink, a power connection and a console feed - the six a physical keyboard's driver is given - one
// port range for each port resource a row can carry, a platform row's further register windows and its
// wired lines, the console UART's tap, and a row's declared registers. A ledger that is full refuses the next entry, and DeviceManager does not look: at five,
// the trusted key sink pushed the console feed out of every keyboard's bind, and nothing a person typed
// reached the console.
pub const MAX_BIND_RESOURCES: usize = 6 + driver_protocol::MAX_PORT_RANGES + driver_protocol::MAX_PLATFORM_WINDOWS + driver_protocol::MAX_PLATFORM_LINES + 2 + driver_protocol::MAX_CONNECTIONS;

// What a rollback does to the world. Separated from the ledger so the ledger can be driven.
//
// `kill` does NOT close the process handle: M4 keeps it until the exit event arrives, which is the
// difference between observing a child die and assuming it did.
pub trait Closes {
	fn kill(&mut self, process: u64);
	fn close(&mut self, handle: u64);
	// The claim's terminal state, or `None` where the release is still running and the answer will
	// arrive on the claim handle.
	fn release(&mut self, claim: u64) -> Option<u32>;
	fn kill_domain(&mut self, domain: u64);
}

// Everything one bind transaction has acquired and not yet handed over.
#[derive(Clone, Copy, Default)]
pub struct Holdings {
	pub domain: u64,
	pub process: u64,
	// The manager's end of the bootstrap channel.
	pub channel: u64,
	pub claim: u64,
	// The DRIVER's end, until the spawn consumes it. Zero afterwards.
	pub driver_side: u64,
	resources: [(u16, u64); MAX_BIND_RESOURCES],
	count: usize,
}

impl Holdings {
	pub fn new() -> Self {
		Self::default()
	}

	// A claim syscall returns both handles together; own both before any further fallible step.
	pub fn claimed(claim: u64, kind: u16, memory: u64) -> Self {
		let mut held = Self { claim, ..Self::default() };
		held.hold(kind, memory);
		held
	}

	// The four an INSTALLED binding holds. A binding that reached `Online` has no untransferred
	// resources and no driver-side channel end - everything the bind assembled either reached the
	// driver or the attempt was rolled back before the binding existed - so those are empty by
	// construction rather than by omission.
	pub fn installed(domain: u64, process: u64, channel: u64, claim: u64) -> Self {
		Self { domain, process, channel, claim, ..Self::default() }
	}

	// Record a resource this attempt has acquired and not yet handed over. Answers false when the
	// ledger is full, which is a bind asking for more than the format carries.
	pub fn hold(&mut self, kind: u16, handle: u64) -> bool {
		if self.count >= MAX_BIND_RESOURCES {
			return false;
		}
		self.resources[self.count] = (kind, handle);
		self.count += 1;
		true
	}

	// That resource has been transferred: it is the driver's now, and a rollback must not close it.
	pub fn handed_over(&mut self, handle: u64) {
		for entry in self.resources[..self.count].iter_mut() {
			if entry.1 == handle {
				entry.1 = 0;
			}
		}
	}

	pub fn resources(&self) -> &[(u16, u64)] {
		&self.resources[..self.count]
	}

	// M4'S STEPS 1 TO 3, IN THE ONE ORDER THERE IS.
	//
	// 1. `SIG_KILL` the process, keeping its handle - the exit is what confirms it, not the kill.
	// 2. Close the manager's own handles: everything acquired and not handed over, then the channel.
	//    AFTER the kill, so a driver cannot be reading one as it goes, and BEFORE the release,
	//    because the release is what tears the device down under them.
	// 3. Release the claim, which STARTS the teardown rather than finishing it.
	//
	// The Domain is not touched here: killing it before the exit and the release would take the
	// process out from under a teardown still reading its handles. That is step 4's, in `settle`.
	pub fn begin_teardown<C: Closes>(&mut self, closes: &mut C) -> Pending {
		if self.process != 0 {
			closes.kill(self.process);
		}
		if self.driver_side != 0 {
			closes.close(self.driver_side);
			self.driver_side = 0;
		}
		for entry in self.resources[..self.count].iter_mut() {
			if entry.1 != 0 {
				closes.close(entry.1);
				entry.1 = 0;
			}
		}
		self.count = 0;
		if self.channel != 0 {
			closes.close(self.channel);
			self.channel = 0;
		}
		// A transaction that took no device has nothing to release and nothing to confirm. That is
		// not the same as a claim that reached `Free`, and it is not a quarantine either.
		let state: Option<u32> = if self.claim == 0 { Some(CLAIM_FREE) } else { closes.release(self.claim) };
		let claim = if state.is_some() {
			if self.claim != 0 {
				closes.close(self.claim);
			}
			0
		} else {
			self.claim
		};
		let pending = Pending { process: self.process, claim, domain: self.domain, exited: self.process == 0, state };
		// Handed to the teardown; a second call finds nothing to do.
		self.process = 0;
		self.claim = 0;
		self.domain = 0;
		pending
	}
}

// `abi::CLAIM_STATE_FREE`, named here so this crate does not depend on `abi` for one number. The
// value is the wire's and changing it in one place without the other is what the test below is for.
pub const CLAIM_FREE: u32 = 0;

// A teardown that has been started and not yet confirmed.
#[derive(Clone, Copy)]
pub struct Pending {
	pub process: u64,
	pub claim: u64,
	pub domain: u64,
	pub exited: bool,
	pub state: Option<u32>,
}

// Where a settled teardown leaves the device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Settled {
	// Both confirmations arrived and the claim reached `Free`: the device is back.
	Free,
	// Something did not confirm, or confirmed as something other than `Free`. Its frames, vectors
	// and grants stay charged and out of circulation.
	Unconfirmed,
}

impl Pending {
	// What the node's queue delivered. Anything else a dying binding emits is about a binding that
	// is already over.
	pub fn note(&mut self, event: BindingEvent) {
		match event {
			BindingEvent::Exited { .. } => self.exited = true,
			BindingEvent::ClaimSettled { state, .. } => self.state = Some(state),
			_ => {}
		}
	}

	// M4'S STEP 4. `Some` once both confirmations are in or the deadline has passed, and only then
	// are the two handles closed and the Domain killed.
	pub fn settle<C: Closes>(&mut self, closes: &mut C, now: u64, deadline: u64) -> Option<Settled> {
		let confirmed: bool = self.exited && self.state.is_some();
		if !confirmed && now < deadline {
			return None;
		}
		let free: bool = confirmed && self.state == Some(CLAIM_FREE);
		if self.process != 0 {
			closes.close(self.process);
			self.process = 0;
		}
		if self.claim != 0 {
			closes.close(self.claim);
			self.claim = 0;
		}
		if self.domain != 0 {
			closes.kill_domain(self.domain);
			closes.close(self.domain);
			self.domain = 0;
		}
		Some(if free { Settled::Free } else { Settled::Unconfirmed })
	}
}

// ------------------------------------------------------------------------ the watchdog's decisions
//
// WHEN TO ASK, WHEN TO GIVE UP, AND WHAT COUNTS AS AN ANSWER - in the crate where a test can drive
// them. The state and its three decisions lived in DeviceManager, and the refusal tests M7 names
// could therefore only compare enum variants and integers: they would have passed against a
// supervisor that reset its watchdog on any frame, any generation and any sequence, which is exactly
// what `rt::heartbeat` used to do and what the milestone exists to have stopped doing.
#[derive(Clone, Copy, Default)]
pub struct Heartbeat {
	// The entry's declared deadline in ticks, or 0 for a driver that is not supervised this way.
	deadline: u32,
	// The sequence the outstanding `PING` was sent with, and whether one is outstanding.
	sequence: u32,
	awaiting: bool,
	// THE TICK THE OUTSTANDING `PING` WAS DELIVERED AT, or None while none was: a driver whose queue had no room was never
	// asked, so nothing it says answers - its silence runs all the same, and only the deadline settles that beat.
	sent: Option<u64>,
	// When the next `PING` is due, and when an outstanding one stops being answerable.
	due: u64,
	expires: u64,
	// Expiry is final even while the node's event queue cannot accept its verdict. A late reply
	// cannot revive this watchdog; the next binding starts its own schedule through `arm` - or,
	// for a supervisor that answers a miss with something other than a teardown, through `resume`.
	spent: bool,
	expiry_pending: bool,
	// How many deadlines this binding has missed, counting the ones its supervisor chose not to
	// act on. Cumulative for the binding and reset only by `arm`, because that is the record of
	// what this driver did and not a gauge of what it is doing now.
	missed: u32,
}

// What the watchdog wants done this tick.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Beat {
	// Nothing is due.
	Idle,
	// Send a `PING` carrying this sequence.
	Ask(u32),
	// The outstanding one was not answered inside the deadline the entry declared.
	Wedged,
}

impl Heartbeat {
	// Arm from the entry's declared deadline. The cadence is `heartbeat_period` and not a second
	// number: a driver always gets one whole period to answer inside the deadline it declared.
	pub fn arm(&mut self, deadline: Option<u32>, now: u64, period: u32) {
		match deadline {
			Some(deadline) if deadline != 0 => *self = Heartbeat { deadline, sequence: 0, awaiting: false, sent: None, due: now.saturating_add(period as u64), expires: 0, spent: false, expiry_pending: false, missed: 0 },
			_ => *self = Heartbeat::default(),
		}
	}

	/// Put this watchdog back to work after a miss its supervisor chose not to tear the driver down
	/// for, and answer how many it has now missed.
	///
	/// EXPIRY IS FINAL FOR A BINDING, NOT FOR A WATCHDOG, and the difference is the whole of what
	/// "left running and marked" means. `spent` exists so a late reply cannot revive a verdict that
	/// has already been acted on - a driver being torn down must not be un-torn-down by an answer
	/// arriving mid-teardown. A supervisor that did NOT act has no verdict to protect: what it has
	/// is a driver still online and still worth asking, and leaving the watchdog spent would leave
	/// it online and never asked again, which is the one outcome nobody chose.
	///
	/// THE COUNT IS WHAT MAKES THE MARK MEAN ANYTHING. "It missed once under load" and "it has
	/// missed four hundred times" are the same state without it, and they are not the same driver.
	pub fn resume(&mut self, now: u64, period: u32) -> u32 {
		self.missed = self.missed.saturating_add(1);
		if !self.supervised() {
			return self.missed;
		}
		self.spent = false;
		self.awaiting = false;
		self.sent = None;
		self.expiry_pending = false;
		self.due = now.saturating_add(period as u64);
		self.missed
	}

	/// PUT THE WATCHDOG BACK TO WORK AFTER A SLEEP, counting nothing: supervision paused while the binding was not
	/// `Online`, so a `PING` outstanding when it suspended is forgotten rather than expired against the sleep, and
	/// the next one is a whole period away.
	pub fn restart(&mut self, now: u64, period: u32) {
		if !self.supervised() {
			return;
		}
		self.spent = false;
		self.awaiting = false;
		self.sent = None;
		self.expiry_pending = false;
		self.expires = 0;
		self.due = now.saturating_add(period as u64);
	}

	/// How many deadlines this binding has missed.
	pub fn missed(&self) -> u32 {
		self.missed
	}

	pub fn supervised(&self) -> bool {
		self.deadline != 0
	}

	pub fn deadline(&self) -> u32 {
		self.deadline
	}

	pub fn awaiting(&self) -> bool {
		self.awaiting
	}

	pub fn expiry_pending(&self) -> bool {
		self.expiry_pending
	}

	// The soonest tick this node needs the wait to come back at, or 0 for "nothing to wake for".
	pub fn wake_at(&self) -> u64 {
		if self.expiry_pending {
			return self.expires;
		}
		if !self.supervised() || self.spent {
			return 0;
		}
		if self.awaiting { self.expires } else { self.due }
	}

	// AN ANSWER THAT ECHOES THE NUMBER IT WAS ASKED WITH, AFTER IT WAS ASKED, AND NOTHING ELSE COUNTS.
	//
	// A pong with a sequence nobody is waiting for - a duplicate, one from an earlier round, one
	// invented - does NOT reset the watchdog. Answers whether it counted, so a caller can say so.
	//
	// `arrived` IS WHEN THE ANSWER CAME and not when it was read, and it is held to both ends of the question: a pong
	// already queued when the ping went out carries a number somebody guessed, and one behind a ping that was never
	// delivered answers nothing at all.
	pub fn answered(&mut self, sequence: u32, arrived: u64, period: u32) -> bool {
		self.expire(arrived);
		if self.spent || !self.awaiting || sequence != self.sequence || !answers_in_time(self.sent, self.expires, arrived) {
			return false;
		}
		self.awaiting = false;
		self.sent = None;
		self.due = arrived.saturating_add(period as u64);
		true
	}

	// Close the outstanding question on the evidence in hand - see `window_closed` for what counts as any. Answers whether
	// an expiry is waiting to be queued, this one or an earlier one the node's queue had no room for.
	pub fn expire(&mut self, evidence: u64) -> bool {
		if self.awaiting && window_closed(self.expires, evidence) {
			self.awaiting = false;
			self.sent = None;
			self.spent = true;
			self.expiry_pending = true;
		}
		self.expiry_pending
	}

	// What to do at `now`. `Ask` hands out the next sequence and starts the deadline; the caller
	// reports whether the send happened, because a channel that has gone is a driver that ended
	// rather than one that is slow.
	//
	// IT SCHEDULES AND DOES NOT JUDGE. `now` past the deadline is no evidence that nothing came (see `window_closed`), so
	// the only `Wedged` from here is an expiry `expire` has already established and nobody has queued yet.
	pub fn tick(&mut self, now: u64) -> Beat {
		if self.expiry_pending {
			return Beat::Wedged;
		}
		if !self.supervised() || self.spent {
			return Beat::Idle;
		}
		if self.awaiting {
			return Beat::Idle;
		}
		if now < self.due {
			return Beat::Idle;
		}
		self.sequence = self.sequence.wrapping_add(1);
		Beat::Ask(self.sequence)
	}

	// Called only after the expiry event has entered the node's ordered queue.
	pub fn expiry_queued(&mut self) {
		self.expiry_pending = false;
	}

	// The `PING` went out, or the driver's queue had no room for it: the deadline for answering starts now either way.
	// `sent` is the tick read just before the send that was delivered, and None for the one that was not.
	pub fn asked(&mut self, now: u64, sent: Option<u64>) {
		self.awaiting = true;
		self.sent = sent;
		self.expires = now.saturating_add(self.deadline as u64);
	}

	// The `PING` could not be sent. Not an answer and not a wedge - stop asking until the next
	// period, and let the exit event arrive on its own.
	pub fn unsendable(&mut self, now: u64) {
		self.due = now.saturating_add(self.deadline as u64);
	}
}

// ------------------------------------------------------------------ which driver a function gets
//
// THE RUNTIME MATCH DECISION, IN THE CRATE WHERE A TEST CAN DRIVE IT.
//
// It was `device_manager::Rule::matches`, private to a binary nothing runs on a host, and the
// host-tested predicate beside it - `system_manifest::MatchRule::overlaps` - is a DIFFERENT
// operation: that one asks whether two rules could both match something, this one asks whether one
// rule matches one function. So the milestone's decisive negative case was checked against neither.
// Deleting the transport check here would have left every named test green while an ordinary PCI
// function whose class byte happens to equal a virtio type was offered to a virtio driver.

// THE TRANSPORT OF A PLATFORM DEVICE: one the firmware describes rather than one that announces itself.
// The same number `abi::TRANSPORT_PLATFORM` is, written here for the reason the struct below gives.
pub const TRANSPORT_PLATFORM: u8 = 2;

// The kinds of platform id a rule may name - `abi::MATCH_ID_*`'s numbers.
pub const PLATFORM_ID_HID: u8 = 1;
pub const PLATFORM_ID_CID: u8 = 2;
pub const PLATFORM_ID_COMPATIBLE: u8 = 3;
pub const PLATFORM_ID_TABLE: u8 = 4;
pub const PLATFORM_ID_CLASS: u8 = 5;

// How many ids a platform device carries, and how long one may be - the ABI's bounds.
pub const PLATFORM_IDS: usize = 8;
pub const PLATFORM_ID_TEXT: usize = 46;

// ONE ID A PLATFORM DEVICE ANSWERS TO: ACPI's hardware or compatible id, a tree's `compatible` string, a
// static table's signature, a method-only device's class.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PlatformId {
	pub kind: u8,
	pub len: u8,
	pub text: [u8; PLATFORM_ID_TEXT],
}

impl Default for PlatformId {
	fn default() -> Self {
		PlatformId { kind: 0, len: 0, text: [0; PLATFORM_ID_TEXT] }
	}
}

impl PlatformId {
	// For a generated registry: a `const` id, which fails the BUILD when the text is past the bound -
	// `system-manifest` refuses such a manifest first, so this is the second wall and not the first.
	pub const fn from_bytes(kind: u8, text: &[u8]) -> Self {
		assert!(!text.is_empty() && text.len() <= PLATFORM_ID_TEXT, "a platform id is 1 to 46 bytes");
		let mut id = PlatformId { kind, len: text.len() as u8, text: [0; PLATFORM_ID_TEXT] };
		let mut at = 0;
		while at < text.len() {
			id.text[at] = text[at];
			at += 1;
		}
		id
	}

	pub fn new(kind: u8, text: &[u8]) -> Option<Self> {
		if text.is_empty() || text.len() > PLATFORM_ID_TEXT {
			return None;
		}
		let mut id = PlatformId { kind, len: text.len() as u8, text: [0; PLATFORM_ID_TEXT] };
		id.text[..text.len()].copy_from_slice(text);
		Some(id)
	}

	pub fn text(&self) -> &[u8] {
		&self.text[..(self.len as usize).min(PLATFORM_ID_TEXT)]
	}
}

// What a discovered function IS, as the matcher reads it. The fields the kernel's inventory carries,
// named here so this crate does not depend on the ABI for a match it performs on integers - and, for a
// platform device, the ids it answers to.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Discovered {
	pub transport: u8,
	pub virtio_type: u32,
	pub class: u8,
	pub subclass: u8,
	pub prog_if: u8,
	pub vendor: u16,
	pub product: u16,
	pub bus: u8,
	pub dev: u8,
	pub func: u8,
	pub platform_ids: [PlatformId; PLATFORM_IDS],
	pub platform_count: u8,
}

impl Discovered {
	// Add an id a platform device answers to; ids past the bound are not kept, which the kernel's own bound
	// makes unreachable.
	pub fn add_platform_id(&mut self, kind: u8, text: &[u8]) {
		let at = self.platform_count as usize;
		if at < PLATFORM_IDS
			&& let Some(id) = PlatformId::new(kind, text)
		{
			self.platform_ids[at] = id;
			self.platform_count += 1;
		}
	}

	pub fn platform_ids(&self) -> &[PlatformId] {
		&self.platform_ids[..(self.platform_count as usize).min(PLATFORM_IDS)]
	}
}

// One registry rule. Every predicate that is PRESENT must hold; `None` is "do not ask", which is not
// the same as "must be absent".
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Match {
	pub transport: Option<u8>,
	pub virtio_type: Option<u32>,
	pub class: Option<u8>,
	pub subclass: Option<u8>,
	pub prog_if: Option<u8>,
	pub vendor: Option<u16>,
	pub product: Option<u16>,
	// bus, dev, func - a rule pinning one function by where it is plugged in.
	pub address: Option<(u8, u8, u8)>,
	// ONE ID A PLATFORM DEVICE MUST ANSWER TO - its kind and text, matched against every id the device
	// carries, so a node listing several `compatible` strings is matched by any of them.
	pub platform: Option<PlatformId>,
}

impl Match {
	pub fn matches(self, found: &Discovered) -> bool {
		if self.class.is_some_and(|class| found.class != class) {
			return false;
		}
		if self.subclass.is_some_and(|subclass| found.subclass != subclass) {
			return false;
		}
		if self.prog_if.is_some_and(|interface| found.prog_if != interface) {
			return false;
		}
		// THE TRANSPORT IS ASKED BEFORE THE TYPE, and that ordering is the whole point of the pair:
		// `virtio_type` is only a virtio number on a function whose transport says so. Without it a
		// rule for virtio type 2 matches anything this system happens to number 2 next - an ordinary
		// PCI function offered to a virtio driver, which is the case M4 exists to prevent.
		if self.transport.is_some_and(|transport| found.transport != transport) {
			return false;
		}
		if self.virtio_type.is_some_and(|kind| found.virtio_type != kind) {
			return false;
		}
		if self.vendor.is_some_and(|vendor| found.vendor != vendor) {
			return false;
		}
		if self.product.is_some_and(|product| found.product != product) {
			return false;
		}
		if let Some((bus, dev, func)) = self.address
			&& (found.bus != bus || found.dev != dev || found.func != func)
		{
			return false;
		}
		if let Some(want) = self.platform
			&& !found.platform_ids().iter().any(|id| id.kind == want.kind && id.text() == want.text())
		{
			return false;
		}
		true
	}
}
