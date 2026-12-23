IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0208 (2026-12-22T06:28:18Z):

Status of this record: FINAL (2026-12-23) - every item is implemented and verified, item 5 in QEMU on the targets it
names. No blocker and nothing left to do.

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
- PASSED on 2026-12-23: item 1's four kernel cases on aarch64 (964 s) and riscv64 (967 s), in a selection of ten tests by
  name (`TEST_SELECTION=... ./test.sh --arch ...`), shipping profile. The rest of the kernel suite was not run there.
- PASSED: the shipping builds of all three targets, `foreign-audit-link` after the relink the runtime's change asks for,
  `./check.sh --refresh dynamic-report` and `--gate dynamic-report`.
- PASSED: `development-lifecycle` (291 s), whose `dev-gpu-restart.py` requires the marker `DeviceManager: pending shutdown
  confirmations and timeout classified`.
- PASSED: `system-suspend-riscv64` (1159 s). Its fixture boot's log has 29 `bind window` lines and no refusal. After the
  refused system suspend `virtio_net` answered 12 ticks after its `BIND` and was read 420 ticks after that; `virtio_console`,
  9 and 345. At the boot the longest wait was 976 ticks. These are the answers the old code timed by the reading.
- PASSED, the gates that read DeviceManager's lines, on x86_64: `acpi`, `serial-handoff`, `virtio-multiport`,
  `qemu-pcie-hotplug`, `qemu-pcie-aer`, `i2c-hid`, `brightness-acpi`, `power-service`, `processor-power`, `typec-ucsi`, `sleep`,
  `watchdog`, `hibernate`, `qemu-ipmi-admin`, `boot-volume-controllers`, `qemu-virtio-iommu-x86_64`; on the ports `tickless-idle`,
  `iommu-aarch64-uefi-gicv2-display`, `iommu-riscv64-uefi-aia-display`, `boot-volume-controllers-aarch64` and `-riscv64`,
  `service-restarts-aarch64` and `-riscv64`, `check-serial-handoff.sh --arch aarch64` (282 s) and `--arch riscv64` (408 s).
  THE LAST TWO FAILED FIRST, with their scenario passed: since the harness gives each cold run a state directory of its own
  the script read `.build/boot/cold-ARCH.log`, a run of October 19. It names the directory itself now, removes the log an
  earlier run left, and reads this run's.
- FOUND AND LEFT ALONE, older than this work: on the emulated ports a driver's heartbeat often comes in after its
  deadline: 20 to 37 lines `stopped answering its control path` in a boot of `boot-volume-controllers-aarch64`, and 15 to 24 in the
  shorter boots of the two IOMMU display gates in every sealed run since October. The driver is marked suspect and left
  running, as before.
- NOT PERFORMED: a sealed release run over this revision.
