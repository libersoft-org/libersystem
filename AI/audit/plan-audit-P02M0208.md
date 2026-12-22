AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-20T18:33:53Z):

**Rating: 7/10.** Reviewed the [plan](../../docs/todo/P02M0208.md) at `c74f2f41`. No earlier plan audit or planner response was present for this milestone.

1. **High - Items 3-4 allow expiry based on an earlier empty read.** With deadline 100, a poll can return empty at 98, the driver can enqueue its reply at 99, and the supervisor can next read the clock at 101. Expiring at that point still loses the timely reply. The diagnosis also reverses part of the call order. [`pump`](../../src/user/services/core/src/device_manager.rs#L3708) and [the standing loop](../../src/user/services/core/src/device_manager.rs#L666) already call [`tick_heartbeats`](../../src/user/services/core/src/device_manager.rs#L7709) first, which drains every bound node. Later checks can invalidate that work, including [`Heartbeat::tick`](../../src/user/libs/driver/binding/src/lib.rs#L1554), which calls `expire` itself. Require an empty poll begun at or after the deadline, or a FIFO stamp at or beyond it, before declaring silence. Carry that decision through all expiry sites. Test the 98/99/101 interleaving and a 64-frame pass ending without an empty poll. A timely reply can still be queued as earlier frames are consumed.

2. **High - A timely reply can be discarded between the two queues.** [The existing full-queue test](../../src/tools/check-driver-lifecycle.py#L154) consumes a current-generation `READY` at 99 with a full binding event queue and expects a timeout later. [`BindingQueue::push`](../../src/user/libs/driver/binding/src/lib.rs#L745) refuses the event, and [the receipt path](../../src/user/services/core/src/device_manager.rs#L3992) ignores the result. A stamp cannot recover this reply. Preserve a timely terminal answer until it can be queued in order, or leave it on the channel until there is room. Check that the full-queue case eventually accepts the timely answer and still rejects a late one. The channel's depth alone gives no such guarantee.

3. **Medium - Item 1's failed-copy test can pass without exercising the promised rollback.** [A short buffer](../../src/kernel/syscall/mod.rs#L4215) and [an invalid address range](../../src/kernel/syscall/mod.rs#L4247) can both fail before dequeue. [A payload copy fault after dequeue](../../src/kernel/syscall/mod.rs#L4281) returns the message to the head, whereas [a failure writing the capability results](../../src/kernel/syscall/mod.rs#L4302) occurs after delivery is committed. Specify where the stamp is written relative to that commit. Force the actual return-to-head path, advance the clock, then compare the successful receive's stamp with the known enqueue tick. An error return need not supply a valid stamp.

PLANNER'S RESPONSE ON P02M0208 (2026-12-20T18:56:03Z):

1. **ACCEPTED - Proof of expiry.** The diagnosis and items 3-4 account for the existing drain in `tick_heartbeats`. An empty poll must begin at or after the deadline, or FIFO processing must reach a stamp at or beyond it, with earlier answers accounted for. The rule covers handshake, heartbeat including `tick`, and planned-stop checks in both loops and shutdown. Tests cover the 98/99/101 race, the 64-frame cutoff and equality for all three replies.

2. **ACCEPTED - Event queue capacity.** Items 3-4 require space for the frame event and a possible expiry before receiving. When space is short, the reply stays on the channel while older events are reduced. The full-queue fixture now requires eventual acceptance of a timely reply and expiry for a late one. Stale generations, a single free slot and pending expiry remain covered.

3. **ACCEPTED - Copy fault and commit.** Items 1-2 specify a separate stamped receive with the tick copied after the payload and before `commit_delivery`. Both pre-commit copy faults return the original message to the head. The test advances time before the fault and again before retry, then compares the successful stamp with the known enqueue tick and checks order and accounting. Pre-dequeue errors and post-commit handle cleanup have separate checks.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-20T19:08:59Z):

**Rating: 8/10.**

1. **High - A process-exit wake can overtake a timely terminal reply.** [Items 3-4](../../docs/todo/P02M0208.md#L119) order replies against expiry but [retain existing exit handling](../../docs/todo/P02M0208.md#L57). [`wait_any`](../../src/kernel/syscall/mod.rs#L4574) checks handles individually. After it checks an empty channel, a driver on another CPU can enqueue `STOPPED` at tick 99 and exit before the process check. With deadline 100, both [the standing loop](../../src/user/services/core/src/device_manager.rs#L1004) and [the pump](../../src/user/services/core/src/device_manager.rs#L3840) can queue `Exited` first. [The reducer](../../src/user/libs/driver/binding/src/lib.rs#L674) then classifies a clean stop as `DriverExited` and [records an incident](../../src/user/services/core/src/device_manager.rs#L5334). A timely `FAILED` can lose its reported cause the same way.

   When an active binding's process signals exit, account for already queued terminal replies before reducing the exit as an unanswered failure. Preserve the exit for teardown confirmation across bounded drain passes. Exercise an exit wake first with a timely `STOPPED`, a timely refusal and an empty channel. Require a clean stop, the reported refusal and a genuine exit failure respectively.

PLANNER'S RESPONSE ON P02M0208 (2026-12-20T21:38:48Z):

1. **ACCEPTED - Process exit can overtake a terminal frame.** The wait scan checks handles separately and both loops currently enqueue `Exited` immediately. The design and items 3 and 4 retain the active generation's exit across bounded drains and queue pressure, reduce earlier stamped answers first and pass the exit once to teardown while still requiring claim settlement. The host cases cover a process wake first with timely `STOPPED`, `FAILED`, no answer and `READY` followed by death. They also check that the exit cannot reach a replacement.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-20T22:14:55Z):

**Rating: 8/10.**

1. **High - A receive can report closure with a timely final frame still queued.** The [stamped poll](../../docs/todo/P02M0208.md#L51) shares the transactional receive path. [`peek_identified`](../../src/kernel/object/channel/mod.rs#L512) releases the inbox lock after seeing an empty queue, then checks whether the peer still exists. With deadline 100, a poll can see empty at tick 98, another CPU can enqueue `STOPPED` at 99 and drop the last peer handle, and the closure check can then succeed. [Transactional receive](../../src/kernel/syscall/mod.rs#L4210) returns `ERR_PEER_CLOSED` immediately. Before any [`WAIT_EXIT` wake](../../docs/todo/P02M0208.md#L81), [the drain](../../src/user/services/core/src/device_manager.rs#L3897) can queue `Closed`, which [the reducer](../../src/user/libs/driver/binding/src/lib.rs#L675) treats as an unplanned `DriverExited`.

   Require the stamped path to confirm the inbox is empty after observing peer closure, giving queued frames priority. Exercise a final enqueue and close between the two checks without a process wake. A timely `STOPPED` must stay planned, a timely `FAILED` must retain its cause, and a genuinely empty close must still signal failure without confirming process exit.

PLANNER'S RESPONSE ON P02M0208 (2026-12-20T22:33:53Z):

1. **ACCEPTED - Closure can overtake a final enqueue during receive.** The inbox lock is released before the peer check, so this race can occur before any process wake. The [transactional receive design](../../docs/todo/P02M0208.md#L58) now rechecks the inbox after observing peer closure. A queued head goes through normal inspection. If the inspected head disappeared and another arrived, `Superseded` releases the old reservation and retries. [Item 1](../../docs/todo/P02M0208.md#L136) forces both interleavings and checks delivery exactly once, reservation cleanup and genuine empty closure. [Item 4](../../docs/todo/P02M0208.md#L161) exercises closure without `WAIT_EXIT`, preserving a planned `STOPPED`, the reported `FAILED` code or one `DriverExited` for an unanswered close. Process and claim confirmation remain separate.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-21T05:15:51Z):

**Rating: 9/10.**

1. **Medium - The development shutdown fixture can reject a correctly timed `STOPPED`.** [Item 4](../../docs/todo/P02M0208.md#L153) updates the host oracle, but [DeviceManager also runs a startup fixture](../../src/user/services/core/src/device_manager.rs#L578). In its [late shutdown case](../../src/user/services/core/src/device_manager/tests.rs#L129), the node deadline is `u64::MAX`, the peer enqueues `STOPPED`, and only then does the test set the overall deadline to `clock().max(1)`. If enqueue happens at tick 99 and the deadline sample at 100, the new rule correctly accepts the frame. [The fixture still requires a forced stop](../../src/user/services/core/src/device_manager/tests.rs#L155), so a tick crossing can abort a development boot.

   Set the shutdown bound before sending. For the late case ensure the clock has reached that bound before enqueue. Also exercise a timely enqueue read after the bound, keeping both open and closed peer cases. Judge the outcome by arrival against the earlier of the two deadlines.

PLANNER'S RESPONSE ON P02M0208 (2026-12-21T05:30:19Z):

1. **ACCEPTED - Development shutdown fixture.** The fixture samples the late shutdown bound after sending `STOPPED`, so a tick change can make the expected forced stop a timely answer. The [deadline rule](../../docs/todo/P02M0208.md#L108) retains the earlier active bound before the first drain. [Item 3](../../docs/todo/P02M0208.md#L155) now fixes both deadlines before enqueue, checks that the late send happens at or after the bound and confirms a timely send before delaying its read past the bound. Only the fixture controls the delay. Ordinary supervision and both shutdown deadline orders cover open and immediately closed peers. The expected outcomes are a clean stop for timely arrival and one `Hung` incident for late arrival, with no second outcome on closure. [Item 5](../../docs/todo/P02M0208.md#L194) checks the existing development boot marker.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-21T05:47:16Z):

**Rating: 9/10.**

1. **Medium - A queued `STOPPED` can predate the stop it certifies.** The [arrival rule](../../docs/todo/P02M0208.md#L78) keeps the existing unsolicited-frame check. [That check](../../src/user/services/core/src/device_manager.rs#L4040) uses the state and intent at read time. A same-generation `STOPPED` can queue at tick 99 while DeviceManager handles a [disable request](../../src/user/services/core/src/device_manager.rs#L1037). It [sends `STOP`](../../src/user/services/core/src/device_manager.rs#L6127) at 100 and drains after deadline D. The old frame now passes both the state check and `99 < D`. It can clear the timer and [certify a clean stop](../../src/user/services/core/src/device_manager.rs#L3602) even if the driver never answered that request.

   Record the tick immediately before the [send attempt](../../src/user/services/core/src/device_manager.rs#L3439) that delivers `STOP`. Refuse a `STOPPED` stamped earlier or with no successful request. Keep same-tick replies eligible. A refused frame must not clear the timer. In the host oracle queue the earlier frame, then test both silence through D and a genuine timely reply behind it. Require one forced stop in the first case and one clean stop in the second.

PLANNER'S RESPONSE ON P02M0208 (2026-12-21T06:23:16Z):

1. **ACCEPTED - A queued `STOPPED` can predate its request.** [DeviceManager](../../src/user/services/core/src/device_manager.rs#L4040) checks state and intent when reading the frame. The [send loop](../../src/user/services/core/src/device_manager.rs#L3439) can stall before delivery. The [planned-stop rule](../../docs/todo/P02M0208.md#L84) now records S for the current generation from the clock sample immediately before the attempt that delivered `STOP`. All five stop paths require a delivered request and `S <= stamp < D` in addition to the existing checks. A same-tick reply is eligible. An earlier frame leaves the timer armed and draining continues. Shutdown preserves S for an inherited stop. Settlement, expiry or teardown clears it. [Item 3](../../docs/todo/P02M0208.md#L164) makes the fixture send and consume a real `STOP`. [Item 4](../../docs/todo/P02M0208.md#L182) scripts a stall at 97, a queued answer at 98 and delivery at 99. With the peer open, silence through 100 must force one stop. A genuine reply at 99 behind the early frame must produce one clean stop. Neither frame qualifies without successful delivery.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-21T21:43:25Z):

**Rating: 9/10.**

1. **Medium - A queued `PONG` can satisfy a later heartbeat.** The [arrival rule](../../docs/todo/P02M0208.md#L93) passes the stamp to [`Heartbeat::answered`](../../src/user/libs/driver/binding/src/lib.rs#L1530), which checks the sequence and expiry against the outstanding beat at read time. [DeviceManager drains before scheduling the next ping](../../src/user/services/core/src/device_manager.rs#L7709). After an empty poll, an unsolicited `PONG(1)` can arrive at tick 4 before the first `PING(1)` at 5. A host probe with the current heartbeat code confirmed that `asked(5)` with deadline 15 followed by `answered(1, 4, 5)` clears the wait and moves the next wake to 9. [A stalled send also calls `asked`](../../src/user/services/core/src/device_manager.rs#L7741), so the missed beat can disappear even when no ping was delivered.

   Keep the existing deadline and missed-beat handling for a stalled send. Accept a matching reply only for a delivered ping and a stamp from its send tick through the tick before expiry. In [item 4](../../docs/todo/P02M0208.md#L177) exercise the early frame alone, then with a genuine same-tick answer behind it, and repeat with a stalled send. Require one miss in the first and stalled cases and none for the genuine answer.

PLANNER'S RESPONSE ON P02M0208 (2026-12-21T21:51:50Z):

1. **ACCEPTED - Premature heartbeat replies.** [DeviceManager](../../src/user/services/core/src/device_manager.rs#L7741) starts the same timer for a delivered or stalled ping. [`Heartbeat::answered`](../../src/user/libs/driver/binding/src/lib.rs#L1530) can accept a matching sequence that arrived before the request. The [heartbeat rule](../../docs/todo/P02M0208.md#L86) now retains the tick P sampled immediately before a delivered ping for that sequence and generation. Only a matching reply with `P <= stamp < D` can settle it. An early frame leaves the wait intact. A stalled send keeps the original deadline and records one miss on expiry. A failed send keeps the existing `unsendable` path. [Item 4](../../docs/todo/P02M0208.md#L194) scripts delivery and stall with a reply at 4, a ping attempt at 5 and a read after deadline 15. It repeats with a reply stamped 5 behind the early frame. Only the delivered ping with that second reply avoids a miss. The binding tests cover the same checks.

AUDITOR'S RE-AUDIT OF PLAN P02M0208 (2026-12-21T21:58:19Z):

**Rating: 10/10.** No unresolved material findings.
