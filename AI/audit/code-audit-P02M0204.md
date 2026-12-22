# Code audit record - P02M0204

IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0204 (2026-12-22T07:27:00Z):

Status of this record: IN PROGRESS - items 1 to 8 are implemented and verified on the host and, boot by boot, on x86_64. The run of
the whole tree's gates on x86_64 and the two ports are under way; what has not been run is named below.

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
  verification model and `docs/verification/P02M0177-guest-cases.md`). Twenty-six boots by name on x86_64, each a way of failing;
  what is asked of each is written over it in the file. The ports have a gate each, `service-restarts-aarch64` and
  `service-restarts-riscv64`: one boot, `on-a-port`, that goes through a first start and a first bind that are lost, a crash
  loop, what `restartctl` says of it, and a restart the policy asks for with the settings and the boot count after it. `trace` writes every step of every start, every driver's bind,
  failure and wait with its tick, and `alive` puts the watchdog's question to ServiceManager without pause and says how
  late the latest answer was. The gate reads delays from the failure they are counted from and counts launches; it does
  not infer either from the console. Where a hardware watchdog is armed QEMU's run state is read as well.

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
- `lico` never received its own directory, with or without this milestone: the grant follows the volumes' terminator and
  was read in its place. The oracle's overlap case needs that grant, so `lico.rs` reads it through the existing
  `VolumeSet::recv_grant`. `licoview` and `licoedit` read theirs the same wrong way and are left as they are - see below.

**Decisions worth a reviewer's attention**

- `restartctl set` with no target is refused. The plan does not say what it would mean, the two defaults count different
  things, and a guess would change the one the operator did not mean.
- The faults of item 8 are words that a DEVELOPMENT build carries out (`service_manager/faults.rs`,
  `device_manager/faults.rs`, and two files beside a file in `storage/src/service.rs`). They come from the harness over
  fw_cfg for a boot (`BOOT_PROFILE_DRILL`, development kernel only) or from the development hook of the admin channel.
  They do what a kernel, a service or a loader could do and decide nothing: the code that answers them is the one a
  shipping build runs. In a shipping build `Supervisor::mark` is an empty inline function and nothing else of it exists.

**Found and left alone, as outside this milestone**

- `licoview` and `licoedit` lose their asset directory the same way `lico` did.
- `touch` never does anything: it reads its volumes before the clock, and PermissionManager hands the clock over first.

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
  kernel and scripted services: 86 scenarios, 48 mutations. `process-launches` (5 and 11), `restartctl` (7 and 11),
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

In QEMU, x86_64, a development build:
- The first run of the whole `service-restarts` gate passed 23 of its 26 boots in 2661 s. `no-disk` found the
  quarantine described above. `drivers-that-end` and `drivers-under-an-operator` failed on a setting an earlier boot had
  left on the disk they share; that boot takes it back now. `no-disk` and `on-a-port` passed on their own afterwards.
- NOT YET RUN on the final tree: the whole gate again, the gates beside it, and both ports.
