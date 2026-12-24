IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0205 (2026-12-22T06:30:05Z):

Status of this record: FINAL (2026-12-23) - every item is implemented and verified, on the host and in QEMU on x86_64,
aarch64 and riscv64.

**Implemented**

- Item 1, what is stored and what is not known.
  - `src/user/services/logic/src/config_tree.rs`: the one codec of the tree file and the three ways a read can end
    (a tree, whole or broken off; confirmed absence; unreadable), `Load` and the bounded `Reload`.
  - `config_store.rs`: ConfigService's decisions - ownership of the reserved namespace by connection, seals, reads that
    fall back to the defaults only for ordinary keys, no write while the stored tree is unknown, and an edit whose write
    was delivered and not acknowledged is `CommitUncertain` until the tree has been read again.
  - `core/src/config_service.rs` is the wire and the volume around it. The directory client is scoped before ConfigService
    is given it, and a mint that fails is a failed start. It was written in `service_manager/bootstrap.rs`; P02M0204
    replaced that file, and the same rule is now in `service_manager/roles.rs` and `start.rs`.
- Item 2, the order of phase two.
  - `phase_two.rs`: the answers to `DRIVERS` staged by tag and taken whole, the `EXCLUDE` answer with one byte per
    offered disk, and the choice of the media roles over the disks that are left.
  - `drive_runtime_drivers` sends `POLICYTREE` (a read-only client of ConfigService's directory) ahead of `DRIVERS`, waits
    with one deadline, and gives no disk to any media role when the set is not complete. Every offered disk is kept until
    then and an unused one is closed once.
- Item 3, DeviceManager.
  - `device_policy.rs`: the record keys, the boot's `Snapshot`, and `Store`, one queue over the owner's connection for
    lookups, edits, queries, incidents and the sweep of stale incidents. `config_owner.rs` is the conversation: one
    request in flight, matched by connection and correlation, a late reply read and dropped.
  - `core/src/device_manager/policy.rs`: what each finished piece of work does to a node and whom it answers.
    `StoredPolicy::read` is the boot's one read; `decide_bound` takes a disabled disk down by the operator's own path;
    `decide_unbound` settles every other node before the first is started; `admits_arrival`/`admits_bind` hold an arrival
    until phase two has gone over the table, or until the owner has answered for both records.
  - `core/src/device_manager.rs`: `POLICYTREE`, the new order at `DRIVERS`, `Node::{arrival,departed,policy_pending,
    incident_serial}`, the owner's connection in the one wait set, replies kept with their caller.
    `apply_policy(Enable)` leaves a planned stop that began while the write was on its way its reason and its landing.
  - `ServiceManager` relaunches ConfigService by the manifest's plan, which includes `POLICYOWNER`, and hands the client
    end to DeviceManager from the standing loop until it is delivered. The fallback to an ordinary connection is gone.
  - `user/services/manifest.toml`: `service-util` names its providers (`base-proto`, `wire`, `lsrt`), because the new
    modules use the interfaces' types and the shared library is linked against them.
  - `lsdev` says when it is not known whether a preference was stored.

**Decisions worth a reviewer's attention**

- A fault the bus reports about a row that has no node yet, between the drain at `DRIVERS` and the end of phase two, is
  kept and applied once phase two has made the node. Without that the earlier drain would lose it: before this change
  such an event stayed in the channel until the standing loop. The host oracle found that applying it before the first
  bind did nothing, because the binding table has no edge from `Unbound` into a teardown.
- In a development build StorageService opens a file without the right to map it while one named `<file>.unmapped`
  stands beside it (`Volume::held_unmapped`, `storage/src/service.rs`). This is the fixture item 5 asks for: ConfigService
  sees what a kernel that refuses the mapping would show it, and no code of its own knows about the fixture. It was first
  written into ConfigService, which as a dynamically linked program is never built with the development feature, so the
  first two guest runs did not exercise it. A shipping build does not contain it.
- The media cases of `boot-volume-controllers` use the FAT disk every guest of the harness already has as the first
  controller in probe order and add a second one, so they need two boots and not five.
  On aarch64 and riscv64 the disk the firmware starts from is a FAT volume too. The first port run showed `vol://media`
  going on to it once the fixture disk was turned off, which is the rule at work and not what that case is about, so the
  harness gives that disk an address of its own (`ESP_DISK_ADDR`, `src/harness/qemu-run.sh`) and the case turns it off
  with the first one.

**Verification**

- PASSED: `service_logic` host tests for the five new modules.
- PASSED: `python3 src/tools/check-driver-event-dispatch.py`, which runs `check-device-policy.py`. That script now
  compiles `device_manager/policy.rs` whole against the real queue and the interfaces' own dispatchers: 17 cases and 16
  named mutations, each rejected at its own assertion.
- PASSED: `check-provider-routing.py`, `check-provider-catalogue.py`, `check-bootstrap-plan.py`, `check-one-wait.sh`,
  `check-no-fixed-provider-slots.sh`, `check-supervisor-waits.sh` (which now covers DeviceManager's own modules too).
- PASSED on x86_64, development build, each gate's script run by itself:
  - `check-boot-volume-controllers.sh`, 1149 s. Its first run failed after 870 s on two defects of the new cases
    themselves (what the cases waited for, not what the system did); they were corrected and the whole gate run again.
  - `check-tpm-tool.sh`, 502 s, and `check-hibernate.sh`, 13 boots, 2815 s: the FAT roots chosen after `DRIVERS`.
  - `check-qemu-pcie-hotplug.sh`, 219 s: a returning device held by its stored disable, with the replacement's tree
    readable and with it withheld. It failed twice before the fixture was moved into StorageService.
- These four ran before P02M0204 changed ServiceManager. On the tree with both, on x86_64: `boot-volume-controllers`
  (1059 s), `qemu-tpm-tool` (510 s), `qemu-pcie-hotplug` (218 s) and `hibernate` with its 13 boots (2482 s).
- PASSED on the ports, over the final product source, development builds:
  - `boot-volume-controllers-aarch64`, 4330 s, and `-riscv64`, 5641 s. The case of the media disks failed on aarch64
    twice before that: on the firmware's FAT disk described above, and on a line of DeviceManager's that another program's line had
    been printed into; that line and the one about the system volume are printed whole now (`say_line`).
  - `check-tpm-tool.sh --arch aarch64`, 1442 s, and `--arch riscv64`, 1859 s.
  - `hibernate-ports-aarch64`, 2484 s, and `-riscv64`, 4053 s: the restore under the new
    order of the boot. The unrelated device whose disable is stored is part of `hibernate` on x86_64 and not of these.
  - The device that is away while ConfigService is replaced: the boot `a-device-comes-back` of `service-restarts-aarch64` and
    `-riscv64` (`src/tools/check-service-restarts.py`), mapped and unmapped (427 s, 637 s). The gate that holds it on x86_64
    drives the standing development instance, and a port has none.
- PASSED with shipping builds on all three targets: the kernel suite's reserved-namespace test.
- FOUND AND NOT CHANGED, because it is older than this work and outside it: the `touch` tool never works. It takes its
  volumes before its clock (`user/apps/tools/src/touch.rs`), and PermissionManager sends the clock first.
- NOT PERFORMED: a sealed release run over this revision.
