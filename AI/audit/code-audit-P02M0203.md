IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0203 (2026-12-22T05:52:50Z):

Status of this record: FINAL (2026-12-23) - every item is implemented, and verified on the host and in QEMU on x86_64,
aarch64 and riscv64. No blocker and nothing left to do.

**Implemented**

- Item 1, staging instead of a lifecycle.
  - `src/tools/system-manifest/src/lib.rs`: `DriverLifecycle::BootCritical` is gone. The two lifecycle rules are one
    staging rule: `stage = "pinned"` is refused for a driver that provides no `block`; a `block` provider staged on the
    volume stays allowed.
  - `src/user/services/manifest.toml`: `ahci`, `nvme` and `virtio_blk` declare `lifecycle = "function"` and stay pinned;
    their comments no longer state a class-wide cost.
  - `src/user/services/core/build.rs`, `Entry::bootstrap` in `device_manager.rs`: the registry's flag, derived from the
    staging. Used for phase-one selection and for skipping the duplicate phase-two start.
  - `launch_volume_drivers`: a bootstrap function counts as online only while its node is `Online`, matched by the
    kernel's device index; a failed sibling counts as tracked and failed. `report_state` reads the vector before it moves
    into `Recovery`.
  - Wording in `docs/DYNAMIC_LINKING.md`, `src/tools/mkpackages/src/main.rs`, `src/tools/check-driver-protocol-note.sh`,
    `service_manager.rs` and `system_graph_service.rs`.
- Item 2: `src/user/services/storage/src/service.rs` writes `FORMAT_SERVED` (5) for the one probe `vol://system` is served
  from. `parse_classification_report` (`service_manager/bootstrap.rs`) keeps one byte per probe and the length check,
  accepts 5, refuses an unknown code, two served markers, and any served marker on a memory boot. Neither LiberFS code
  fills a media role.
- Item 3: `probe_devices` (`device_manager.rs`) keeps the identity behind each position of the phase-one hand-off, zero
  handles included. `announce_system_root` (`bootstrap.rs`) sends one `SYSVOL` before `DRIVERS`: the served probe's index,
  or the memory variant when the live hand-off itself succeeded; nothing when the table names no disk.
  `driver_binding::SystemRoot` (`Unknown`, `Disk(BindingId)`, `Memory`) owns the message, `resolve` and `protects`. The
  standing loop resolves it once; a later message, a wrong length or an index with no device leaves it as it was.
- Item 4: `Node::protected(root)`; `decide_policy` and `driver_binding::decide_retry` take the answer as an argument, and
  `load_stored_policy` skips a protected node without touching its keys. Unknown protects every bootstrap node; a disk
  protects its function under any generation; memory protects none.
- Item 5: `src/idl/device.lsidl` (regenerated `device-proto` and `docs/gen/liber/device/v1.md`) and `lsdev`: "this device
  holds or may hold the system volume, so it takes no policy".
- Item 6: `check-provider-routing.py` (production parser and message, seven mutations), `check-device-claim-result.py`
  (split so another check can use its fixture), the new `check-device-policy.py` (production `load_stored_policy`,
  `PolicyView::apply`, `start_candidate_at` and `launch_volume_drivers` over a config store and a bus), and the
  `driver_binding` and `system-manifest` unit tests. `check-driver-event-dispatch.py` runs the new check, so it belongs to
  the existing `driver-event-dispatch` gate.
- Item 7: `src/tools/check-boot-volume-controllers.sh` gained the same-kind pairs (NVMe, AHCI, virtio-blk; three boots
  each) and the live case (two boots); `src/harness/qemu-run.sh` takes `SYSTEM_DISK_ADDR`. The paired disk is the later
  probe on two kinds and the earlier one on AHCI. Rows are resolved by PCI address in `lsdev`, from a boot before the one
  that issues the verbs.
  - THE LIVE CASE IS ASKED ON x86_64 ALONE, and the gate says so where it is not: there is no live medium for aarch64 or
    riscv64, whose boot takes the system volume from its own disk. What a volume in memory means to DeviceManager is one
    piece of code on every target and is held by the host cases of item 6.

**Decisions the plan left open**

- With an unresolvable root nothing is sent and nothing is guessed: DeviceManager stays at `Unknown`, which protects every
  bootstrap node - today's behaviour, not a new failure.
- `check-device-policy.py` is a script of the existing gate and not a gate of its own: it reads the same file by the same
  means as the four beside it.

**Changed since by the milestones done after it**

- P02M0204 replaced `service_manager/bootstrap.rs`. The report's parser and the `SYSVOL` message are in
  `service_manager/phase.rs` and the delivery of the storage roles in `service_manager/roles.rs`; the rules above are the
  same and `check-provider-routing.py` reads them where they are now.
- P02M0205 added two boots to `boot-volume-controllers`, which makes nineteen on x86_64.

**Found by the port runs**

- `DeviceManager: the system volume is on 0.24.0; that device refuses policy` was printed in seven pieces, and on aarch64
  another program's line landed inside it. It is one write now (`report_system_root`, through `say_line`), and so is
  `... stopped cleanly: ...` (`resolve_teardown`), which the same gate reads.

**Verification**

- PASSED: `cargo test` in `src/tools/system-manifest` (32 tests; the new staging test was run against the old rule first
  and failed there).
- PASSED: the `driver-binding` tests as a host crate (98 tests).
- PASSED: `check-provider-routing.py`, `check-driver-event-dispatch.py` (which runs `check-device-policy.py` and
  `check-device-claim-result.py`), `check-driver-protocol-note.sh`. Each named mutation is compiled and has to fail on its
  own assertion: a class-wide refusal, verbs or stored policy reaching the system disk, a stored disable that does not
  hold, a failed sibling counted online, a bypassed format check.
- PASSED on x86_64: the `boot-volume-controllers` gate, 17 boots, over the development image of this tree
  (2026-12-22 06:12Z to 06:27Z). Its first run stopped at the NVMe pair: the product had refused as required and the
  check's own reader of the answer had not found it, because the harness prints its "sent" line between the prompt and
  the echoed command. The reader was corrected and the whole gate run again.
- PASSED on the final tree, 2026-12-23: `./check.sh --gate boot-volume-controllers` (1059 s, nineteen boots),
  `--gate boot-volume-controllers-aarch64` (4330 s) and `--gate boot-volume-controllers-riscv64` (5641 s), seventeen boots
  each, without the live case.
- The two port gates FAILED on the way, for the gate and for one line of output, not for the rule. On aarch64, first run:
  the media case took the firmware's own FAT partition for a fault (see P02M0205's record). Second run: the torn line named
  above. The riscv64 runs beside them were stopped by hand, since the same two things were ahead of them.
- PASSED on the final tree: `driver-event-dispatch`, `provider-routing`, `one-wait`, `no-fixed-provider-slots`,
  `supervisor-waits`, `driver-protocol-note`, `source-hygiene`, `dynamic-report`, `foreign-audit-link`.
- NOT PERFORMED: a sealed release run over this revision.
