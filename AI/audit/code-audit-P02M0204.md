# Code audit record - P02M0204

IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0204 (2026-12-22T07:27:00Z):

Status of this record: FINAL (2026-12-23) - every item is implemented and verified, on the host and in QEMU on x86_64,
aarch64 and riscv64. The milestone is COMPLETE (2026-12-26): the owner confirmed the one departure from the plan's rule 5,
described under the decisions below.

**Implemented**

- Item 1, the policy core, in `src/user/services/logic/src/` and host-tested there:
  - `restart_policy.rs`: the policy, the stored record's text and keys, the shipped defaults, the bounds of every
    parameter, how a default and a named override combine, and the refusals an operator is given.
  - `restart_schedule.rs`: a streak of failures (`Streak`), its due tick worked out from the failure whenever it is asked
    for, so that a changed delay counts from the failure and a lowered limit ends the run; the healthy reset; which
    failures of a run are said.
  - `reboot_guard.rs`: the count of boots that were not healthy, one increment a boot, and when a policy may restart.
  - `start_failure.rs` with `src/abi/src/boot_report.rs`: the class of every start failure and the one decoder of a
    service's report. `driver_settings.rs`: what one device's driver is under. `request_line.rs`: one request at a time on
    a shared connection, with a late answer read and dropped before the next one.
  - `service_lifecycle.rs`: which `Absent` services may be started now, with the restore barrier and a sleep's deferral.
- Item 2, the carrier and cleanup.
  - `rt::fail_bootstrap` carries a class and a reason, and every call site in `user/services/core/src/*_service.rs` and
    the other programs of that crate names its class.
  - `process_service.rs`: `launch_prepared` and `launch_prepared_limited` answer with the typed cause from the open, the
    dependencies, the identity checks, the loader and the kernel's allocations; the bootstrap end is given up exactly once;
    a prepared program with no observer is abandoned and answered `Again`.
  - `log_service.rs` and `session_service.rs` report after their roles were checked; `kernel/test_suites/kernel.rs` gives
    LogService its `SERVE` before it waits for the report.
  - `kernel/object/domain/mod.rs`, `Domain::new_child`: a retired child slot of a parent that is not the root is used
    again, in place, under the child-list lock; three kernel tests in `domain/tests.rs`.
- Item 3, ServiceManager. `service_manager.rs` is one event loop (`Supervisor::turn`) and the tables it goes by; there is
  no wait anywhere else in it. `bootstrap.rs` is gone. Its modules under `service_manager/`:
  - `start.rs`: a start as a series of steps (`Attempt`), each of which is taken when what it waits for is there, under
    the one deadline of the whole start; `roles.rs`: what each role is filled with, published only once the start is over;
  - `stop.rs`: counting a failure and what comes of it, `then`, the reaping of an instance and its Domain, an operator's
    stop; `shutdown.rs` and `sleep.rs`: the orderly power verbs and the sleep transaction as the loop's own work;
  - `broker.rs`: what other programs ask the supervisor to find, answered `OK`, `DOWN` or `DENIED`; `io.rs`: requests that
    are sent without waiting and answered by the loop; `doors.rs`: the supervisor's own endpoints;
  - `journal.rs`: the events, sent on a connection of the supervisor's own and never waited for, each written at most once;
  - `policy.rs`: the stored settings, the one writer of `service.restart.*`, the reboot guard's counter, the operator's
    edits, and the settings' delivery to DeviceManager; `phase.rs`, `restore.rs`: DeviceManager's reports and the restore
    barrier; `lifecycle.rs`: the published state.
- Item 4, ConfigService: `RESTARTOWNER`, the second owner of a reserved namespace beside `POLICYOWNER`, in
  `config_store.rs` and `config_service.rs`; the manifest's role and its validation in `tools/system-manifest`.
- Item 5, DeviceManager: `device_manager/restarts.rs` holds the settings it was given and applies them to waiting
  devices; `driver_binding`'s attempt budget counts failures in a run and is cleared by a healthy interval; the system
  disk's driver keeps its fixed limits and says so; `device.lsidl` carries the policy, what is spent and what is due.
- Item 6, PermissionManager: `permission_manager/restart_grants.rs`, the vocabulary's `restart-policy`, the grants that may
  be missing for `restartctl` alone, and its asking the supervisor again for a service whose connection is gone.
- Item 7, `restartctl` (`user/apps/tools/src/restartctl.rs`, `restartctl/command.rs`, `restartctl/report.rs`).

- Item 8, the oracle: `src/tools/check-service-restarts.py`, the gate `service-restarts` (registered in `check.sh`, the
  verification model and `docs/verification/P02M0177-guest-cases.md`). Twenty-seven boots by name on x86_64, each a way of failing;
  what is asked of each is written over it in the file. The ports have a gate each, `service-restarts-aarch64` and
  `service-restarts-riscv64`: `on-a-port`, that goes through a first start and a first bind that are lost, a crash loop,
  what `restartctl` says of it, and a restart the policy asks for, with the settings and the boot count after it; and
  `a-device-comes-back`, which is P02M0205's. `trace` writes every step of every start, every driver's bind,
  failure and wait with its tick, and `alive` puts the watchdog's question to ServiceManager without pause and says how
  late the latest answer was. The gate reads delays from the failure they are counted from and counts launches; it does
  not infer either from the console. Where a hardware watchdog is armed QEMU's run state is read as well.
  On a port `alive` is allowed fifteen seconds and not the fraction of a second x86_64 is held to. The reason is the core
  described at the end of this record and not ServiceManager: on aarch64 153 ticks late before the storage service and
  280 to 480 as the services come up, the same with `trace` and without it; up to 995 on riscv64. The boot after the restart has the hardware watchdog armed
  from the moment its service starts, with the numbers it ships with, and is not reset.

**Defects found by the oracle, in the product, and fixed**

- A LIVE BOOT STOPPED AFTER THE IMAGE COMPONENT (`service_manager/restore.rs`). A storage service in memory never takes the
  hibernation connection, so asking it to let writes go came back closed and barred the whole boot. `ask_release` no
  longer asks one that is in memory. Scenario and mutation "a copy in memory is asked to let writes go"; guest boots
  `no-disk` and `nothing-to-count-on`.
- A SERVICE'S QUESTIONS WENT OUT ON THE ROOT CONNECTIONS ARE MINTED FROM. NetworkService and PowerService asked
  ConfigService on the supervisor's own end of its root (`kind = "client"` in the manifest). A mint's answer says nothing
  but that it is one, so a start given up with a question out left an answer that was taken for the next connection, and
  every later one was the one before it: with ConfigService held up for twelve seconds PermissionManager was given no
  configuration and the boot had no shell. Before this milestone the supervisor asked and waited in turn, which hid it.
  The two rows, ResourceManager's `PROCESS` and the shell's `STORAGE` are `kind = "factory"` now. Scenario
  `deliveries::no_service_asks_on_a_root_connections_are_minted_from`, which named all of them on the old manifest, and a
  mutation; guest boot `a-boot-nobody-wrote-down`.
- `device_service` did not link once it named `service_logic` for one constant: `device_reply.rs` holds it for both users.
- A DEVICE THAT HAD BEEN GIVEN BACK WAS QUARANTINED FOR THE BOOT (`device_manager.rs`, `resolve_teardown`). A wait hands
  over one ready handle a pass, the lowest first. With the drivers of eight disks failing at once two of them were not
  reached before their teardown's deadline, and were called unconfirmed with the exit and the settled claim both waiting
  on their handles. The two handles are looked at before that is said, and one half of a confirmation is still not the
  whole. Case and two mutations in `check-driver-lifecycle.py`; guest boot `no-disk`, which failed in the first run of the
  whole gate and had passed when run alone.
- A BOOT DID NOT FIT ITS WINDOW ANY MORE. Rule 5 ends a start made in the boot no later than the boot's own thirty
  seconds, so what used to make a boot late now failed whatever was being started at that moment. The gates
  `boot-volume-controllers` and `processor-power` came to no shell that way: PermissionManager was being launched as the
  window closed, and it cannot be started twice. The rule itself is the departure below; two causes of the delay were
  removed as well:
  - ProcessorPowerService waited ten seconds at every start for a first power source, which a machine without one never
    reports; the subscription's `snapshot-end` ends that wait now (`processor_power_service.rs`, `drain_power_now`). Older
    than this milestone, and harmless until a start had an end.
  - THE FAULTS OF ITEM 8 SLOWED THE BUILD THEY ARE IN: `device_manager/faults.rs` asked the kernel for the harness's words
    at every step of every bind, and the kernel reads them from fw_cfg a byte at a time; the storage service looked for a
    fault file beside every file it opened. The words are asked for once and the file is looked for beside `config.tree`
    alone. Neither is in a shipping build.
  - MEASURED on one machine (NVMe, two cores, no network, development build), by the kernel's own line "the chain settled
    in N of 3000 tick(s)": 2803 and 2816 before these milestones (`git show` of that commit built in an overlay), 2501 to
    2541 with this one and the ten seconds gone, 2070 with both causes removed. A boot from the live medium
    with four cores, timed on the host to the shell: 36.7 and 36.9 s before, 29.8 and 29.9 s now.
  `service-restarts` holds it: in a boot with nothing wrong in it no service fails and the kernel does not report the end
  of the window.
- THE HARNESS GAVE UP ON A BURIED PROMPT IN THE MOMENT IT WOULD HAVE ASKED FOR IT AGAIN (`src/harness/scenario.py`,
  `teardown`). `qemu-ipmi-admin` failed twice with every step passed. In the kept log BmcService's line about the
  completed boot, which comes up to two seconds after the shell, stands behind the prompt the teardown's Ctrl+C had drawn;
  the gate passed before, and that the boot's changed timing moved the line there is inferred, not measured. A cold prompt wait types an empty line after five quiet seconds, and the teardown waited five.
  It waits for longer than that quiet now. `harness-test.py`,
  `test_the_teardown_waits_for_a_buried_prompt_to_be_asked_for_again`, failed on the old wait first.
- `lico` never received its own directory, with or without this milestone: the grant follows the volumes' terminator and
  was read in its place. The oracle's overlap case needs that grant, so `lico.rs` reads it through the existing
  `VolumeSet::recv_grant`. `licoview` and `licoedit` read theirs the same wrong way and are left as they are - see below.

**Decisions worth a reviewer's attention**

- `restartctl set` with no target is refused. The plan does not say what it would mean, the two defaults count different
  things, and a guess would change the one the operator did not mean.
- ONE DEPARTURE FROM THE PLAN, CONFIRMED BY THE OWNER ON 2026-12-26 (`start.rs`, `begin_start`). Rule 5 caps every start
  made during the boot by the boot's remaining time. Carried out as written, it cost the machine its shell whenever the
  boot took longer than its window and one of the nine services that are started once was coming up as it closed:
  PermissionManager, ConsoleService, DisplayService, InputService, four storage services and the shell. Such a boot is not
  a broken one: a development boot from the live medium settled at 2907 of 3000 ticks before these milestones, and with
  four failures recovered from as the plan asks, a boot is over the window by itself. Before the milestone it came up
  late. So a start that cannot be made again has its own fifteen seconds (on the machine's scale) and is not cut by the
  end of the boot; everything that can be made again is cut as the rule says, and started again with a whole start's
  time. Scenario `starts::the_end_of_the_boot_does_not_end_a_start_that_is_the_only_one` and a mutation that carries out
  the rule as written. The owner's answer was to leave it so; the plan's rule 5 states the exception now, and no code
  changed with the answer.
- The faults of item 8 are words that a DEVELOPMENT build carries out (`service_manager/faults.rs`,
  `device_manager/faults.rs`, and two files beside a file in `storage/src/service.rs`). They come from the harness over
  fw_cfg for a boot (`BOOT_PROFILE_DRILL`, development kernel only) or from the development hook of the admin channel.
  They do what a kernel, a service or a loader could do and decide nothing: the code that answers them is the one a
  shipping build runs. In a shipping build `Supervisor::mark` is an empty inline function and nothing else of it exists.

**Found and left alone, as outside this milestone**

- `licoview` and `licoedit` lose their asset directory the same way `lico` did.
- `brightness_policy.rs` waits two seconds at every start on a machine with no power source, as ProcessorPowerService
  waited ten: `drain_power_now` there passes the same `snapshot-end` by. It fails nothing.
- `touch` never does anything: it reads its volumes before the clock, and PermissionManager hands the clock over first.
- EVERY PROGRAM RUNS ON ONE CORE (`src/kernel/sched/mod.rs`, `enqueue`: a woken thread is queued on its waker's core, "it
  needs no balancer"). Found while looking for what held `alive` up on the ports. In an aarch64 guest with four
  cores the four run queues were read 3636 times over QEMU's monitor during 130 s of a boot: no thread
  was ever current or queued on cores 1 to 3, and up to 25 were queued on core 0. A module is mapped in one system call
  with interrupts masked, which the debug kernel takes up to two seconds for under emulation, so any program's answer can
  wait that long, and more than once. Read the same way on x86_64, 1765 times in 60 s of a boot: nothing on cores 1 to 3
  either, though core 1 had run something for a moment between two readings. riscv64 was not read.

**What the QEMU oracle does not show, and where it is held instead**

- That each scoped storage connection refuses the other's directory: the guest shows each side reaching its own (settings
  saved by `lico`, the tree read again, the administrators' records recovered); the refusal is the storage scope's own.
- That bonds survive the bond store's late retry: this machine has none, so the retry is shown to open its file without a
  complaint and nothing more.
- `restartctl` without the `restart-policy` grant: `check-restartctl.py`, on the host.
- A device whose binds are spent across two candidates: the gate shows one candidate's three binds and that a second
  candidate is not tried after them; the count kept across candidates is DeviceManager's `boot_attempt_budget` case, which
  every development boot runs before its first bind.

**Verification**

On the host, over this tree; each check that names mutations compiles every one and requires it to fail on its own
assertion:
- PASSED: `cargo test` of `service_logic` (1079, one ignored), `driver_binding` (103), `system-manifest` (32), and of the
  verification model (176) with `verify-model check`: consistent.
- PASSED: `./check.sh --gate service-supervision` - the real `service_manager.rs` and its modules against a simulated
  kernel and scripted services: 87 scenarios, 49 mutations. `process-launches` (5 and 11), `restartctl` (7 and 11),
  `bootstrap-plan`, `provider-routing`, `driver-event-dispatch` with its five scripts, `one-wait`,
  `no-fixed-provider-slots`, `supervisor-waits`, `grant-vocabulary`, `declared-interfaces`, `forwarded-abi`, `host-tests`,
  `kernel-allocations`, `source-hygiene`, `no-suppression`, `test-tags`, `gate-oracles`, `component-oracles`,
  `verify-scheduler`, `run-verdict`, `guest-verdict`, `boot-harness`, `concurrent-selection`, `build-order`,
  `dynamic-report-regressions`, `trust-profile`, `artifact-metadata`, `boot-manifest`, `volume-layout`,
  `staged-consistency`. `source-hygiene` and `kernel-allocations` failed first, on two scripts of the milestones beside
  this one and on a test's own allocation in the channel code, and passed once these were corrected.

In the x86_64 kernel suite, over a shipping build:
- PASSED: `--tags channel,domain,capability-tcb,syscall,config,service,permission-service,process-service,component,
  volume-layout,boot,lico` (246 tests) and `--tags dynamic,process,storage` (182). In the first of them two of the new
  Domain tests hung: one expression of the TEST took the same list's lock twice. The tests were corrected, the kernel
  was not, and the three of them and `init_package_starts_system_manager`, which the tag run's three minutes had cut
  short, passed in a run of their own (4 tests, 57 s). Until then these tests had been compiled and never run.

In QEMU, development builds:
- PASSED: `service-restarts` on x86_64, 27 boots, 2343 s, over the final product source. Its first whole run passed 23 of
  26 boots: `no-disk` found the quarantine described above, and two failed on a setting an earlier boot had left on the
  disk they share, which that boot takes back now.
- PASSED: `service-restarts-aarch64`, 1147 s, and `service-restarts-riscv64`, 1704 s, two boots each. The gate failed three
  times on the ports before that, each time on its own account: it named x86_64's sound card; it held `alive` to a limit
  taken from x86_64's settings; and it waited for a restarted guest whose QEMU ends with the restart (`-no-reboot`). It
  starts the machine again from its disk now, and QEMU's own report has to name a reset.
- PASSED on x86_64, the gates beside it: `processor-power`, `qemu-pcie-aer`, `i2c-hid`, `brightness-acpi`, `power-service`,
  `typec-ucsi`, `sleep`, `watchdog`, `development-lifecycle`, `qemu-ipmi-admin` (after two failures of the harness, described
  above), `qemu-virtio-iommu-x86_64`, `boot-volume-controllers`, and once more
  after the last correction of the product `virtio-multiport` (63 s), `qemu-tpm-tool` (510 s), `serial-handoff` (192 s),
  `hibernate` (13 boots, 2482 s), `acpi` (322 s), `qemu-pcie-hotplug` (218 s); then `boot-harness` and `source-hygiene`.
- PASSED on x86_64 after the gate's own last changes, which are the ports': its boots `first-boot`, `restarted-by-a-policy`
  and `a-boot-nobody-wrote-down`. The other 24 were not run again after those.
- PASSED on the ports: ten selected kernel tests with a shipping build on each (964 s, 967 s), the new Domain tests and
  `init_package_starts_system_manager` among them; `tickless-idle`; `system-suspend-riscv64`; `hibernate-ports` and
  `boot-volume-controllers` on both; both IOMMU display gates;
  `check-serial-handoff.sh --arch aarch64` (282 s) and `--arch riscv64` (408 s),
  after a correction of the script, which read an old run's log (P02M0208's record).
- MEASURED on riscv64: with `trace` and `alive` the gate's boots settled at 38056 and 38987 of the 40000 ticks a port's boot
  is given; without them a development boot settled at about 30000.
- PASSED: `verify-model release-required --write` left the list as it is, and `check` accepts the model.
- NOT PERFORMED: `capability-model`, which explores a specification this work does not touch; a sealed release run over this
  revision.
