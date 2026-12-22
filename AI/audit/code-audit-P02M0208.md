IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0208 (2026-12-22T06:28:18Z):

Status of this record: IN PROGRESS - items 1 to 4 are implemented and verified on x86_64 and on the host; the ports'
kernel cases, the development boot marker and the suspend gate wait for the end of the job.

**Implemented**

- Item 1, the kernel's stamp.
  - `src/kernel/object/channel/mod.rs`: `Message.arrived`, written once at enqueue from the scheduler's tick, travels with
    the message through every receive, a return to the head included. The identified receive answers with it.
  - `src/kernel/syscall/mod.rs`, `src/abi/src/lib.rs`: `SYS_CHANNEL_RECV_CAPS_STAMPED` (137) and `RECV_CAPS_STAMP_WORD`.
    The older call's layout and behaviour are unchanged; the stamped one writes one word more, before the commit, so a
    fault on it puts the message back.
  - A final enqueue between an empty observation and the peer check is delivered before `ERR_PEER_CLOSED`.
  - Kernel tests in `object/channel/tests.rs` (three new) and `object/capability_tcb/tests.rs`
    (`..._a_stamped_receive_that_fails_keeps_the_message_and_its_arrival`).
- Item 2, the runtime. `src/user/runtime/rt/src/lib.rs`: `PolledStamped` and `try_recv_caps_stamped` beside
  `try_recv_caps`.
- Item 3, DeviceManager.
  - `src/user/libs/driver/binding/src/lib.rs`: `window_closed` (one expiry decision, equality is closed),
    `answers_in_time` (an answer counts between the question's delivery and the deadline), `handshake_expired` and
    `Heartbeat::{answered,expire,asked}` over evidence and arrival rather than over the reading clock, `EventQueue::room`.
  - `src/user/services/core/src/device_manager.rs`: `Exchange` holds a node's question, its deadline and its delivery
    tick; `send_with_room_at`/`send_stop` answer with the tick the message was delivered; `drain_frames` takes the clock
    before each poll, reads no frame it has no queue room for, and reports whether the channel is known to be empty;
    `expire_window`, `expire_heartbeat` and `expire_planned_stop` act only on an empty poll whose clock was already at the
    deadline. `node_woke` reads the channel before it queues an exit, so the answer a driver gave before it died is the
    outcome. `advance` drops a watchdog verdict that a stop has overtaken.
  - `report_bind_window`: `bind window <driver> = N tick(s) from BIND to READY, read M tick(s) after it arrived`, and for a
    refused one by how much it missed. The line's beginning, which `check-typec-ucsi.sh` and the `pcie-hotplug` scenario
    match, is unchanged.
  - `device_manager/tests.rs`: `planned_stop_deadlines` sends a real `STOP`, consumes it on the synthetic driver end, and
    drives timely and late answers with the peer open and closed under both orders of the two bounds.
- Item 4, the host oracle. `src/tools/check-driver-lifecycle.py` has an independent enqueue clock and read clock and
  compiles the production drain, handshake, heartbeat, stop and reducer paths. 27 cases, each named mutation compiled and
  required to fail on its own assertion, the old read-time judgement among them.
- `src/tools/check-driver-event-dispatch.py`: the dispatch shape it holds includes the superseded watchdog verdict, with a
  mutation of its own. `check-device-manager-progress.py`, `check-device-claim-result.py` and `check-device-policy.py`
  follow the changed signatures.

**Verification**

- PASSED: `./test.sh --arch x86_64 --tags channel,capability-tcb,syscall` - 121 tests, the new ones among them.
- PASSED: `driver_binding` host tests (103), `abi` host tests (28).
- PASSED: `python3 src/tools/check-driver-event-dispatch.py` with its five sub-checks. It failed once on the real tree
  before this record: its expected dispatch text did not have the superseded-verdict clause. The expectation was
  extended and a mutation added.
- PASSED: `check-provider-routing.py`, `check-provider-catalogue.py`, `check-one-wait.sh`,
  `check-no-fixed-provider-slots.sh`, `check-supervisor-waits.sh`.
- PASSED: the x86_64 shipping build.
- NOT YET RUN: the kernel cases on aarch64 and riscv64, the development boot marker, `system-suspend-riscv64`, the audit
  relink and the dynamic report. All wait for the end of the job.
