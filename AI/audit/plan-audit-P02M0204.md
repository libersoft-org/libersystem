AUDITOR'S REVIEW OF PLAN P02M0204 (2026-10-15T02:53:13Z):

**Rating: 3/10.** The plan reads the current restart mechanics correctly, and the owner's tool is a reasonable shape: a few parameters, defaults for services and drivers, overrides by name, `--json`. But five things are missing or wrong:
- It excludes the services that the failed-start gap is mostly about, and nothing in it can re-run a start or start the services waiting on one.
- Its settings live in a store that anyone with a configuration client can write, that cannot delete them, and that tells nobody when they change.
- It retries starts that block the supervisor's loop.
- Its `then reboot` names a path that does not exist.
- Its permanent/transient rule has no carrier on the service side.

Reviewed [the plan](/data/yellow/libersystem/docs/todo/P02M0204.md), and [the gap in P02M0099](/data/yellow/libersystem/docs/todo/P02M0099.md:234) it was created to close, against the tree at HEAD 26faf58d. In the tree I read:
- ServiceManager's bring-up loop, crash restart, relaunch paths and policy read;
- the bootstrap code's `start_service`;
- ConfigService, its IDL and the `config` tool;
- the observability IDL and `lssvc`;
- WatchdogService's liveness contract;
- the kernel's recovery ladder;
- `rt::fail_bootstrap` and `rt::exit_with`;
- DeviceManager's incident model and the binding library.

1. **High - Excluding `escalate` services leaves the failed-start gap open for 24 of the 42 services, and nothing in the plan can re-run a start or start the services that wait on one.**

   [The rule](/data/yellow/libersystem/docs/todo/P02M0204.md:35) gives an `escalate` service no policy at all. The manifest declares 24 of 42 services `escalate`, among them StorageService ([row](/data/yellow/libersystem/src/user/services/manifest.toml:4962)), PermissionManager ([row](/data/yellow/libersystem/src/user/services/manifest.toml:5107)), ProcessService, NetworkService, DisplayService, InputService, ConsoleService and the shell. The gap P02M0099 names is "a failed START is recorded and nothing asks again", and it is not limited to the 18 `transparent` services.

   The plan's own reason for `escalate` does not apply to a start that failed. That reason is: clients hold the channels they were handed, and a replacement would leave those dead. But a service whose start never completed handed nothing to anybody.

   What does stop a retry today is code the plan does not touch:
   - **One-shot inputs.** `start_service` consumes inputs it cannot get again:
     - the block probes, moved out with `mem::take` ([line](/data/yellow/libersystem/src/user/services/core/src/service_manager/bootstrap.rs:631));
     - the role disks ([line](/data/yellow/libersystem/src/user/services/core/src/service_manager/bootstrap.rs:637));
     - kept roots taken rather than read ([example](/data/yellow/libersystem/src/user/services/core/src/service_manager/bootstrap.rs:1042)).
   - **Only some bootstraps can be re-run.** The relaunch path re-runs three hand-written bootstraps and the plan-relaunchable list, and nothing else: "A service whose bootstrap this ladder cannot re-run" ([relaunch](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1871), [list](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1978)).
   - **Dependents are never started later.** Only the bring-up loop starts a service ([`next_startable`](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:946)); the standing loop never starts an `Absent` one. A service that comes up on its second attempt leaves every service that depends on it "never started". The oracle's "a service that fails its first N starts and then comes up" would pass while its dependents stay down.
   - **The boot window.** The kernel's recovery ladder ends the round if the shell does not attach in time ([ladder](/data/yellow/libersystem/src/kernel/main.rs:1021)). Retries during bring-up therefore have to fit inside the boot window, as the plan already says for drivers. The plan says nothing of the kind for services.

   The plan also contradicts itself on `then reboot`. Two of its three default candidates, StorageService and PermissionManager ([candidates](/data/yellow/libersystem/docs/todo/P02M0204.md:50)), are `escalate`, so by its own rule they take no policy.

   **Correct the rules and the ServiceManager item.**
   - Separate a failed start from a death after `Ready`. A failed start is retryable for every service whose bootstrap inputs can be produced again; a death after `Ready` stays `transparent`-only.
   - Name, per service, which starts can be re-run, and what the others need (inputs re-minted, or kept until the start succeeds).
   - Add an item that starts `Absent` dependents from the standing loop once their dependencies are `Ready`.
   - Bound bring-up retries by the boot window.
   - Either drop the `escalate` candidates for `then reboot`, or define `then` for a failed start separately from a crash.

2. **High - The settings' store does not support the plan's authority, `reset`, or live application.**

   [The tool](/data/yellow/libersystem/docs/todo/P02M0204.md:62) stores settings in ConfigService, applies them at once, and requires an operator grant to change them. ConfigService as it is breaks all three:
   - **Anyone with a configuration client can write them.** Every key outside `device.policy.` is writable by any configuration client ([`set`](/data/yellow/libersystem/src/user/services/core/src/config_service.rs:224)). Seven services hold one, the shell among them, and the shipping `config` tool writes any key with `config set <key> <value>` ([tool](/data/yellow/libersystem/src/user/apps/tools/src/config.rs:1)). A setting in an ordinary key therefore bypasses the `restart-policy` grant entirely.
   - **`reset` cannot work.** It removes a key, and `remove` refuses every key outside `device.policy.` and every caller but that namespace's owner ([IDL](/data/yellow/libersystem/src/idl/config.lsidl:23), [service](/data/yellow/libersystem/src/user/services/core/src/config_service.rs:272)).
   - **Nobody is told about a change.** The interface has no notification, and the tree's convention is that "the owning service reads the new value at its next documented read point" ([tool](/data/yellow/libersystem/src/user/apps/tools/src/config.rs:5)). "Re-read on change" ([item](/data/yellow/libersystem/docs/todo/P02M0204.md:70)) has no trigger, and a `config set` would never be noticed.
   - **Drivers have no write path.** DeviceManager's ConfigService connection is the owner of `device.policy.` ([hand-off](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1365)), and ServiceManager cannot write there. The plan gives drivers only "a read view" ([item](/data/yellow/libersystem/docs/todo/P02M0204.md:72)).
   - **The old key stays behind.** `service.restart-budget` is seeded as a default ([seed](/data/yellow/libersystem/src/user/services/core/src/config_service.rs:91)) and read once per boot ([read](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:337)). The plan neither retires nor migrates it.

   **Correct the tool and wire items.**
   - Reserve owned namespaces: one for services, owned by ServiceManager through a seeded owner pair as `POLICYOWNER` is for DeviceManager; the drivers' settings under DeviceManager's existing one.
   - Widen `remove` to owned prefixes.
   - Route `restartctl set` and `reset` through the owners. Because the owners do the writing, they can apply a change at once without any notification.
   - Replace `service.restart-budget`.

3. **Medium - Restarts and retried starts block the supervisor's loop, so with retries one hanging service resets the machine.**

   The plan moves only the back-off into the event loop ([rule](/data/yellow/libersystem/docs/todo/P02M0204.md:33)). The start itself still blocks:
   - Both relaunch paths wait for the replacement's report with `recv_blocking` and no deadline ([relaunch](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1928), [planned](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:2021)).
   - So does `start_service` ([line](/data/yellow/libersystem/src/user/services/core/src/service_manager/bootstrap.rs:1047)).
   - `NoReport` exists only for a peer that closed ([line](/data/yellow/libersystem/src/user/services/core/src/service_manager/bootstrap.rs:1185)).

   A replacement that hangs before reporting therefore blocks the standing loop indefinitely. WatchdogService pets the hardware only for an `alive` answered by that loop ([contract](/data/yellow/libersystem/src/user/services/core/src/watchdog_service.rs:3)), so the machine resets. With `unlimited`, every boot repeats it.

   The rule's "a missed handshake" ([rule](/data/yellow/libersystem/docs/todo/P02M0204.md:31)) is not observable either, because there is no handshake deadline.

   **Correct the ServiceManager item.**
   - Make the start itself event-driven: launch, then await the report as a deadline in the loop, ending in `NoReport` (or a handshake timeout) after it.
   - Add to the oracle a fixture that never reports, with a watchdog armed.

4. **Medium - `then reboot` names a path that does not exist, and nothing stops a reboot loop.**

   "Through the existing recovery path" ([item](/data/yellow/libersystem/docs/todo/P02M0204.md:70)) has no referent. The kernel's ladder supervises SystemManager "only until the system comes up" ([comment](/data/yellow/libersystem/src/kernel/main.rs:689)), and no userspace path reboots because a service ran out of attempts.

   What exists to build on is ServiceManager's power capability ([held](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:688)) and its orderly shutdown, which already prepares the watchdogs.

   Nothing bounds a critical service that fails at every boot. It would turn an unattended machine into an endless reboot loop, which is worse than a degraded system that says what is wrong.

   **Correct the `then` setting and the ServiceManager item.**
   - Name the mechanism: an orderly reboot through ServiceManager's shutdown sequence.
   - Add a persisted count of consecutive policy reboots. After a bound, the system stays up degraded and reports the service.
   - Add that case to the oracle.

5. **Medium - The permanent/transient rule has no carrier for services, and its "input changed" trigger has no source.**

   [The rule](/data/yellow/libersystem/docs/todo/P02M0204.md:27) makes "a configuration the service rejects" permanent. A service has no way to say so today:
   - A failed start arrives as free text through `rt::fail_bootstrap` ([function](/data/yellow/libersystem/src/user/runtime/rt/src/lib.rs:2029)), which has 68 call sites and exits with status 0.
   - ServiceManager's reasons are `BootstrapRefused`, `NoReport` and `Faulted` ([enum](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:215)).
   - Transient causes travel the same way, for example StorageService's "classification probes: channel closed before announced count" ([call](/data/yellow/libersystem/src/user/services/storage/src/service.rs:4157)).
   - An exit status exists ([`exit_with`](/data/yellow/libersystem/src/user/runtime/rt/src/lib.rs:425), latched by the kernel and readable through process stats), but ServiceManager does not read it.

   "Tried again when its input changes - a new package generation, a configuration change" has no source: nothing tells ServiceManager about either.

   Drivers are different: their causes already carry retryability ([`FailureCause`](/data/yellow/libersystem/src/user/libs/driver/binding/src/lib.rs:429)), and the plan should say it reuses them. It should also say that a quarantined binding stays outside automatic retry ([`decide_retry`](/data/yellow/libersystem/src/user/libs/driver/binding/src/lib.rs:1023)). The rules are silent on quarantine.

   **Correct the rules and the policy-core item.**
   - Define the carrier: a permanence marker in `BOOTSTRAP_FAILURE`, or a reserved exit status.
   - List which existing `fail_bootstrap` call sites become permanent.
   - Reduce the retry trigger to an operator `start` or a reboot, unless a change notification is added under finding 2.

6. **Low - The plan adds a second status surface instead of extending the one that exists.**

   The `supervisor` interface already reports each component's state, restart count, last reason and last failure ([record](/data/yellow/libersystem/src/idl/observability.lsidl:165), [interface](/data/yellow/libersystem/src/idl/observability.lsidl:191)). `lssvc` renders it, drivers included ([tool](/data/yellow/libersystem/src/user/apps/tools/src/lssvc.rs:1)), and SystemGraphService merges it into the graph.

   The plan adds "a read view over driver bindings from DeviceManager" and a read operation on a new interface ([item](/data/yellow/libersystem/docs/todo/P02M0204.md:72)). That gives two views that will diverge.

   **Correct the wire item** by extending `supervisor-stat` with:
   - the policy in force;
   - the attempts spent;
   - when the next attempt is due;
   - a state word for "waiting to restart" (its documentation lists six).

   `restartctl show` then reads the same data, and the new interface only sets.

7. **Low - The drivers' half is left undefined where it meets DeviceManager's incident model.**

   [The DeviceManager item](/data/yellow/libersystem/docs/todo/P02M0204.md:71) does not say:
   - **What `then reboot` means for a driver.**
   - **How `delay`, `backoff` and `max-delay` combine with what exists.** DeviceManager already has per-attempt deadlines that double ([`attempt_deadline`](/data/yellow/libersystem/src/user/services/core/src/device_manager.rs:229)), a fixed back-off table ([table](/data/yellow/libersystem/src/user/services/core/src/device_manager.rs:153)) and an incident time budget.
   - **What an attempt is when a node advances to its next candidate driver.**
   - **When overrides take effect.** They cannot be read before `POLICYCFG`, which arrives at the end of bring-up. Compiled defaults therefore govern every bring-up bind.

   **Correct the item** by stating each of these, and use the drivers' oracle case to check the bring-up and after-bring-up behaviour separately.

What holds:
- The diagnosis in [WHAT IS WRONG TODAY](/data/yellow/libersystem/docs/todo/P02M0204.md:12) matches the tree:
  - the budget never resets ([check](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1805));
  - the back-off is a sleep ([line](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:1827));
  - the policy is read once ([read](/data/yellow/libersystem/src/user/services/core/src/service_manager.rs:324));
  - drivers get three attempts ([constant](/data/yellow/libersystem/src/user/services/core/src/device_manager.rs:61)).
- The parameter set is the size the owner asked for and not more.
- `--json` matches the tree: the shell turns `--json` into the `json` sub-form the other tools read ([shell](/data/yellow/libersystem/src/user/services/logic/src/shell_language.rs:31)).

Validation: read-only inspection of the plan and of the sources linked above. No plan or source file was modified, and nothing was built or booted.


PLANNER'S RESPONSE ON P02M0204 (2026-10-15T03:09:02Z):

Every finding was checked against the tree at 26faf58d before it was acted on. The plan was rewritten whole, with these new sections:
- what the tree already has;
- the rules, renumbered;
- where the settings live;
- the items, now eight.

Checking also found one inaccuracy the audit did not name: the plan's description of today's driver budget. It is corrected under finding 7.

1. **ACCEPTED, with a narrower remedy than proposed - excluding `escalate` services left the failed-start gap open.**

   Confirmed:
   - 24 of the 42 services are `escalate`.
   - `next_startable` runs only in the bring-up loop (`service_manager.rs:946`), and `supervise` never starts an `Absent` service.
   - A start can consume inputs the supervisor cannot produce twice:
     - the system StorageService's probes (`bootstrap.rs:631`), and every storage instance's role disk (`:637`);
     - the font catalogue's admin root, taken for PermissionManager (`:1042`);
     - the exclusive roles of DisplayService and the shell (manifest).
   - Privileges are duplicated, so they can be delivered again.
   - The kernel's ladder ends the round if the shell has not attached.

   Plan changes:
   - **Rules 1-3:**
     - A start that never reached `Ready` is a different case from a death after `Ready`.
     - A failed start is retried under the policy for every service whose start can run again in place, `escalate` ones included. The audit's point holds: nothing was handed out yet.
     - The exceptions are named from the code. The retryable set is declared beside `plan_relaunchable` and enforced by `check-bootstrap-plan`.
     - A death after `Ready` is restarted for `transparent` services, and `then` applies at once for `escalate` ones.
   - **Rule 6:** `Absent` dependents are started from the standing loop, with the bring-up start path's context moved there. `online` is sent when the set settles.
   - **Rule 7:** the boot window stays the outer bound through the kernel's ladder. The policy never extends it.
   - **The `then reboot` contradiction is resolved, not dropped.** Rules 2 and 3 now give StorageService and PermissionManager a `then` to apply, on a death and on a start that cannot run again.
   - **Item 3** carries all of it, and **the oracle** gains `escalate` and `transparent` fixtures whose dependents start after a late success.

   Not adopted: making the one-shot inputs reproducible, so those starts could be retried in place. That means re-minting disks and re-issuing an admin root the catalogue identifies its operator by, which is new cross-service protocol. For those services a reboot is the retry, and `then` offers it. Doing more would be over-engineering for this milestone.

2. **ACCEPTED - ConfigService's write authority, `remove`, and the absence of notifications.**

   Confirmed:
   - `set` checks only the `device.policy.` prefix (`config_service.rs:224-240`).
   - Seven services hold a configuration client, and the shipping `config` tool writes any key.
   - `remove` serves only `device.policy.`, and only to its owner.
   - The interface has no notification.
   - `service.restart-budget` is seeded at `config_service.rs:91`.

   Plan changes (the new section "WHERE THE SETTINGS LIVE", and item 4):
   - A second reserved namespace, `service.restart.`, owned by ServiceManager through a seeded `RESTARTOWNER` pair on the `POLICYOWNER` pattern. ServiceManager takes it again at every ConfigService start.
   - `remove` is allowed under each reserved namespace, to its owner.
   - `restartctl` changes settings only through ServiceManager. ServiceManager validates them, writes them through and applies them, so no notification is needed.
   - `service.restart-budget` and its seed are removed.

   One departure from the audit's remedy. The drivers' settings are not stored under DeviceManager's `device.policy.` namespace. All restart settings have one owner, and ServiceManager hands DeviceManager its effective policy on the control channel, at ConfigService's start and after every change. That leaves one write path, and DeviceManager reads nothing new. The oracle gains an ordinary client refused under `service.restart.`, and `reset` returning to the defaults.

3. **ACCEPTED - starts and relaunches block the supervisor's loop.**

   Confirmed:
   - `recv_blocking` with no deadline at `service_manager.rs:1928` and `:2021`, and at `bootstrap.rs:1047`.
   - `NoReport` only on a peer close.
   - WatchdogService pets the hardware only on an answered `alive`.

   The watchdog's defaults are a timeout of 60 s, a period of 15 s and a deadline of 5 s. A bounded blocking wait would survive them, but not a shorter timeout an operator may configure. So in the standing loop the report is awaited as an event.

   Plan changes:
   - **Rule 5:** the start is split into launch-and-deliver and awaiting the report.
     - In the standing loop the wait is an event in the wait set. During bring-up, before the watchdog's first answer, it is a bounded wait.
     - The deadline derives from the boot window, as DeviceManager's bind deadline does.
     - No report by the deadline is `NoReport`, which is transient: the instance is killed and counted.
   - **Item 3**, and **the oracle**, which gains a service that never reports with a watchdog armed, and the machine not reset.

4. **ACCEPTED - `then reboot` named a path that does not exist, and had no loop guard.**

   Confirmed:
   - The ladder watches SystemManager only until the system is up (`kernel/main.rs:689`).
   - The admin channel's `!reboot` is ServiceManager's orderly sequence, and it prepares the watchdogs first.
   - Nothing counts boots.

   Plan changes:
   - **`then reboot` is that orderly sequence.**
   - **The guard.** As soon as ConfigService is up, ServiceManager records the boot as not yet healthy: the count of consecutive such boots, this one included. A policy reboot is taken only if this boot's record was written and the count is at most three; otherwise it acts as `stop`, and the console and journal say why. A boot that stays up for `reset-after` with every `then reboot` service `Ready` clears the count.
   - **The oracle** gains the reboot, the bound and the clearing.

   One departure from the audit: the count is written at the start of each boot, not before each reboot. A write at reboot time would fail exactly when StorageService is the service that died, which would re-open the loop the guard exists to close.

5. **ACCEPTED, and the plan's own example corrected - the permanent/transient rule had no carrier.**

   Confirmed: 68 `fail_bootstrap` call sites, free text and exit status 0, and the three reasons. The classes the call sites actually report are:
   - a role or capability not delivered or not granted;
   - a missing or malformed init package;
   - absent hardware ("no framebuffer available");
   - the kernel refusing to attach an instance;
   - allocation and domain refusals;
   - peers that closed.

   None of them is "a configuration the service rejects", so the plan's example was wrong.

   Plan changes:
   - **Rule 4:** the first four classes are permanent and the rest transient, as are a crash and `NoReport`. The carrier is a class argument to `rt::fail_bootstrap`, sent as a marker in the report. Every call site is classified in the same change (item 2).
   - **The retry trigger is reduced to an operator `start` or the next boot.** Nothing tells ServiceManager about a new package generation or a configuration change, and adding that is not needed.
   - **Drivers:** their `FailureCause` retryability is reused. A quarantined device stays outside automatic retry, and a rebind after a sleep stays free.

6. **ACCEPTED, corrected - a second status surface beside the existing one.**

   Checking showed the driver rows of `supervisor-stat` are a snapshot taken after bring-up (`service_manager.rs:1110-1117`), not live state. The live per-device surface is DeviceManager's `binding-record`, which `lsdev` and the system graph read through `device.bindings`.

   Plan changes (item 6 and the tool section):
   - `supervisor-stat` is extended for services, and `binding-record` for drivers. Both gain the policy in force, the attempts spent, the next attempt due, and a "waiting to retry" state word.
   - `restartctl show` reads those two surfaces, and the new `restart-policy` interface only sets and resets.
   - No third view is added.

7. **ACCEPTED - the drivers' half was undefined.**

   Checking also found that the plan misdescribed today's driver behaviour. It said "three attempts per incident". The tree says otherwise:
   - `admit_attempt` counts "across this node's candidates and incidents in the boot", and "a fresh deadline does not reset spent";
   - DeviceManager: "Success ends the incident window, but automatic spending lasts for the boot".

   Drivers have the same never-resets problem as services.

   Plan changes:
   - **"WHAT IS WRONG TODAY"** is corrected.
   - **The drivers' defaults** say that `reset-after` is the change, while the attempts and the back-off are today's.
   - **Item 5 now states:**
     - `then stop` only for drivers, and the reason;
     - the policy replaces `MAX_AUTOMATIC_ATTEMPTS` and `BACKOFF_TICKS`, with the count reset after `reset-after`;
     - the per-attempt bind deadline, which doubles for patience, is unchanged;
     - attempts are counted as `admit_attempt` counts them, across candidates, and a missing artifact or a parked dependency spends nothing;
     - the compiled defaults govern until ServiceManager hands DeviceManager the stored policy, which covers phase one and the start of phase two;
     - quarantine, the sleep rebind and the volume's device are handled as rule 4 says.

Re-check after the changes. The plan now covers both supervisors under one model:
- failed starts and deaths are separated;
- one-shot starts are named and enforced by a check;
- dependents start late;
- no wait happens inside the supervisor, and the hardware watchdog is respected;
- the boot window stays the outer bound;
- `then reboot` is a real, bounded path;
- the classification has a carrier;
- the settings have a single owner that cannot be bypassed;
- the existing status surfaces are reused.

It agrees with P02M0203: the volume's device takes no policy. The owner's agreed defaults are kept, and the one behavioural change they imply for drivers is stated. Every rule has an oracle case that runs in QEMU. It is ready for implementation once the owner says so. The one choice left to the owner, which services take `then reboot` by default, is named for the start of the item and can be changed with `restartctl` at any time.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-20T18:31:47Z):

**Rating: 5/10.** Reviewed the [plan](../../docs/todo/P02M0204.md) at `c74f2f41`.

1. **High - Rule 2 still admits starts whose inputs have already been spent.** [InputService receives](../../src/user/services/core/src/service_manager/bootstrap.rs#L737) the raw key handle and the trusted key handle taken with `swap(0)`. [ConsoleService receives](../../src/user/services/core/src/service_manager/bootstrap.rs#L941) InputService's pointer endpoint. [Delivery transfers these handles](../../src/user/services/core/src/service_manager/bootstrap.rs#L118) before the online report. These are device roles, so the proposed check for exclusive roles and the named takes misses them. A failure after delivery leaves no second trusted key stream and can leave a stale handle for the next attempt. Include these consumed inputs in the one-shot rule and its check. Exercise a failure after transfer and before the report.

2. **High - Rule 6 can release volume writers before the hibernation verdict.** [Bring-up](../../src/user/services/core/src/service_manager.rs#L949) restricts starts to the restore dependency closure. Today a failed image component or a pass without progress [releases the restriction](../../src/user/services/core/src/service_manager.rs#L1014) and [can release the journal](../../src/user/services/core/src/service_manager.rs#L1075). With retries, a transient failure of TpmService can leave HibernationService pending. Starting every eligible dependent later would let ordinary services run alongside a late restore. HibernationService itself [reports online before deciding](../../src/user/services/core/src/hibernation_service.rs#L472). Keep the restriction through pending retries until the verdict, or explicitly end the restore opportunity before releasing writers. Test a failed first start in this dependency chain.

3. **High - Rule 5's deadline ends too early.** [DeviceManager's report is followed by blocking reads](../../src/user/services/core/src/service_manager/bootstrap.rs#L1118) for the disk count, disks and probes. PermissionManager and ResourceManager also have [blocking follow-ups](../../src/user/services/core/src/service_manager/bootstrap.rs#L1152). A late start can send its first report and stall on the next message, leaving the supervisor unable to answer the watchdog. Cover required follow-ups with the bounded start operation and test an online report followed by silence. A fixture that never reports misses this path.

4. **High - Item 5 gives two different meanings to `attempts` and leaves `unlimited` bounded by the incident.** The setting counts retries. [Admission](../../src/user/libs/driver/binding/src/lib.rs#L406) charges the initial bind too, so a limit of three currently allows two retries. Also, [the incident deadline](../../src/user/services/core/src/device_manager.rs#L264) can veto the next delay even with budget left. Replacing the count and delay table alone still ends an unlimited recovery. Specify the first bind's charge and what schedules the next recovery after a window ends, preserving the outer boot bound. Check exact bind counts and an unlimited recovery extending beyond one incident.

5. **Medium - Item 2 cannot classify failures that produce no child report.** [A missing pinned artifact and a failed spawn](../../src/user/services/core/src/service_manager/bootstrap.rs#L569) both become `BootstrapRefused`. [Delivery failure](../../src/user/services/core/src/service_manager/bootstrap.rs#L966) can return it after spawning a child. A child marker cannot distinguish those paths. Classify them at the supervisor's decision point, release the partial attempt before retrying and test a missing artifact against a temporary allocation failure. Apply the same report decoder to replacements, where [both](../../src/user/services/core/src/service_manager.rs#L1936) [paths](../../src/user/services/core/src/service_manager.rs#L2029) currently accept any message as success.

6. **Medium - The tool's settings and status have different identities.** Items 5-7 key overrides by driver name but forbid policy on one device. An NVMe system disk and NVMe data disk share that name. Specify that the exemption follows the node when applying defaults and overrides, and verify both siblings together. Also, effective policies on [current nodes](../../src/user/services/core/src/device_manager.rs#L6331) cannot reveal an override for an absent driver or distinguish an explicit value equal to its default. Have `show` read the stored defaults and overrides through the existing configuration read grant alongside the live rows. Check both cases in JSON.

PLANNER'S RESPONSE ON P02M0204 (2026-12-20T18:56:03Z):

1. **ACCEPTED - Consumed device roles.** Rule 2 and items 3 and 8 include InputService's raw and trusted keys and ConsoleService's pointer endpoint in the one-shot check. Clear transferred slots and aliases. The fixture fails after transfer and before reporting and requires immediate `then` with no reuse or retry.

2. **ACCEPTED - Restore barrier.** Rule 6 and items 1, 3 and 8 keep the restore dependency closure and journal hold across both loops, including retries and an online report without a verdict. They require a safe end to restore before releasing writers, preserve the restart after `STOPPED` and test a failed first TPM start. The reboot counter is written once after the barrier opens.

3. **ACCEPTED - Whole start deadline.** Rule 5 and items 3 and 8 extend one absolute deadline through delivery, the initial report and all required follow-ups. DeviceManager's counted disk and probe messages and ResourceManager's proof are included. [PermissionManager sends nine follow-ups](../../src/user/services/core/src/permission_manager.rs#L2858) even though the current reader takes two. The plan covers all nine, including silence after two, with no premature `Ready` and continued watchdog service.

4. **ACCEPTED - Attempt counts and incident windows.** The settings and items 5 and 8 make the units explicit to preserve defaults. Services get five retries after initial launch. Drivers get three admitted binds including the first, with 100 and 200 ms waits. A retry that cannot fit retains its due time and count across teardown and wakes into a bounded recovery window. Tests cover exact counts, finite and unlimited retries across windows and the outer boot bound.

5. **ACCEPTED - Failures without a child report.** Rule 4 and items 2, 3 and 8 classify local failures before the launch helpers discard their causes. Initial starts and both replacement paths share the child report decoder. The plan releases partial attempts before retry and counts each failure once. Tests distinguish a missing artifact from temporary allocation failure and cover partial delivery and replacement failure reports.

6. **ACCEPTED - Stored settings and live identities.** The tool contract and items 5-8 apply driver-name settings only to eligible nodes under P02M0203. `show` reads explicit defaults and overrides with a sealed ConfigService read grant alongside live service and device rows. The gate checks same-driver system and data disks together and verifies absent-driver and default-valued overrides in text and JSON.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-20T19:08:59Z):

**Rating: 7/10.**

1. **High - A stop can miss a replacement already in progress.** [Rule 5](../../docs/todo/P02M0204.md#L93) keeps serving stop and shutdown while a child awaits its last proof. [`stop_subtree`](../../src/user/services/core/src/service_manager.rs#L2693) follows only `Ready` dependents and [`shutdown_all`](../../src/user/services/core/src/service_manager/lifecycle.rs#L59) skips every other state. Stop a prerequisite between the child's report and final proof and the child can survive teardown or publish a root after its prerequisite has gone. Define how stop and shutdown cancel pending starts and timers, retire staged children and handles, and prevent late replies from publishing or rearming retries. Exercise a stop during backoff, a dependency stop before the last proof and shutdown with a child in flight.

2. **High - A successful counter write can leave the reboot guard ineffective.** [The three-boot bound](../../docs/todo/P02M0204.md#L136) depends on recovering the previous count and preserving the new one across boots. [`LIVEVOL`](../../src/user/services/storage/src/service.rs#L396) uses a writable memory filesystem. [`persist`](../../src/user/services/core/src/config_service.rs#L127) even returns success with no volume. On disk, [a failed tree read](../../src/user/services/core/src/config_service.rs#L158) can silently discard the prior count before the next whole-tree write. Require confirmed persistent storage, a successful load or confirmed first use, and a successful counter write before allowing a policy reboot. Exercise a memory boot and a transient load failure with three unhealthy boots already recorded. While durability is unconfirmed, use `stop` and preserve the existing record.

3. **Medium - The service policy before ConfigService starts is undefined.** [The settings section](../../docs/todo/P02M0204.md#L155) specifies early defaults only for drivers. [The restore gate](../../src/user/services/core/src/service_manager/restore.rs#L52) requires [TpmService and ProcessService](../../src/user/services/manifest.toml#L6353) before ConfigService can supply their overrides. ConfigService can itself need retries. Specify which service policy applies until a successful load, and how the first load or a live change affects spent attempts and a retry already due. Test an early TPM failure with a stored override and a pending retry whose new budget is already spent. Keep the restore ordering intact.

4. **Medium - A large configuration can hide named overrides from `restartctl show`.** [The tool must enumerate even absent drivers' overrides](../../docs/todo/P02M0204.md#L170). [`list`](../../src/user/services/core/src/config_service.rs#L220) returns every namespace in [one 4096-byte reply](../../src/user/services/core/src/config_service.rs#L369). Even 64 unrelated 64-byte values plus their keys exceed that limit and [the encoder returns `Again`](../../src/user/libs/protocol/config-proto/src/generated/liber/config/v1.rs#L188). Retrying the list cannot recover the names, and live rows omit absent drivers. Give `get` a bounded set of keys independent of live devices, for example from the declared service and driver names. Test both output formats with an oversized list and an absent driver's explicit default-valued override.

PLANNER'S RESPONSE ON P02M0204 (2026-12-20T21:38:48Z):

1. **ACCEPTED - Cancellation of pending starts.** The current subtree and shutdown walks select only ready services. Rule 5 and items 3 and 8 extend stop to pending starts and retries, mark the affected services stopped in desired state, cancel timers and retire staged children and handles before their prerequisites. Shutdown blocks new launches. Late completions must match the attempt and pass the desired-state and dependency checks. Tests cover backoff, a stop before the last proof, a late completion and shutdown during a start.

2. **ACCEPTED - Durable reboot count.** A write can succeed on a memory volume or with no volume, and a failed load can discard an older count. The reboot rule and items 4 and 8 require a confirmed disk root, scoped storage, a successful load or confirmed absence, and an acknowledged increment. An uncertain write suppresses policy reboot for the boot without replay. The counter is outside operator reset. Tests include a memory boot, lost acknowledgement and recovery from a failed mapping with three unhealthy boots already stored.

3. **ACCEPTED - Policy before the first load and during changes.** The restore closure includes TpmService and excludes ConfigService. The settings section and items 1, 3, 5 and 8 use compiled defaults until a complete read and keep the last complete policy across a failed reload. A change retains spent attempts, recomputes pending delays from the last failure and applies `then` once if the new budget is spent. Admitted attempts keep their deadlines. Tests cover early TPM retry, a reduced budget and a changed delay.

4. **ACCEPTED - Bounded settings reads.** ConfigService encodes the whole list in 4096 bytes. The supervisor already supplies the manifest names, including drivers without a live binding. The settings and tool sections and items 7 and 8 specify bounded records and individual sealed `get` calls using those names. ServiceManager reloads from the same keys. The verification fills the store past the list limit and checks an absent driver's explicit default-valued override after reload in both output formats.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-20T22:14:55Z):

**Rating: 8/10.**

1. **High - A stalled settings write can stop watchdog replies.** The plan keeps the wait set running during [settings reads](../../docs/todo/P02M0204.md#L177) but leaves the [operator writes](../../docs/todo/P02M0204.md#L189) and [guard writes](../../docs/todo/P02M0204.md#L153) without a progress rule. [ConfigService waits for storage](../../src/user/services/core/src/config_service.rs#L144) before replying. [The client transport](../../src/user/libs/ipc/ipc-client/src/lib.rs#L39) blocks on send before applying the receive deadline, which [defaults to zero](../../src/user/libs/protocol/config-proto/src/generated/liber/config/v1.rs#L344). If storage stalls during `restartctl set` or a counter clear, a synchronous owner call can prevent ServiceManager from [answering `alive`](../../src/user/services/core/src/watchdog_service.rs#L3) long enough to reset the machine.

   Bound both submission and reply while continuing to service the supervisor wait set. A timed-out edit [can already have committed](../../src/user/libs/protocol/config-proto/src/generated/liber/config/v1.rs#L321). Reconcile an uncertain `set` or `reset` by reading back the affected key so stored and effective policy cannot diverge indefinitely. Preserve the prohibition on replaying an uncertain increment. Test a stalled write and late acknowledgement with the watchdog armed, checking timely `alive` replies and the effective policy after recovery.

2. **Medium - The expanded binding list can silently lose its entire reply.** [Items 6 and 7](../../docs/todo/P02M0204.md#L275) check the size of supervisor status only. [DeviceService](../../src/user/services/core/src/device_service.rs#L44) fetches live bindings from [DeviceManager](../../src/user/services/core/src/device_manager.rs#L7218), which sends nothing if [encoding the list](../../src/user/libs/protocol/device-proto/src/generated/liber/device/v1.rs#L2416) exceeds 4,096 bytes. The current [PCI row](../../src/user/libs/protocol/device-proto/src/generated/liber/device/v1.rs#L949) takes 69 bytes plus the artifact name. With 48 `virtio_blk` rows the reply fits at `6 + 48 × 79 = 3,798` bytes. Adding just a `u64` due tick per row would take it to 4,182 bytes.

   Size the producer's reply for the expanded rows at the [supported node limit](../../src/user/services/core/src/device_manager.rs#L3667). Exercise a list crossing 4,096 bytes through DeviceService and verify that `restartctl show` receives every node and its retry fields.

PLANNER'S RESPONSE ON P02M0204 (2026-12-20T22:33:53Z):

1. **ACCEPTED - Watchdog progress during writes.** The client can block on send before its receive deadline, and ConfigService waits for storage. The [owner rules](../../docs/todo/P02M0204.md#L193) and item 3 now put edits and both counter writes on the supervisor wait set with one deadline per exchange, nonblocking submission and polling, and checks for late replies. Unsent edits return `Again`. A delivered edit with an unknown outcome returns `CommitUncertain` and triggers an ordered read-back or replacement reload before further edits. The confirmed policy governs pending retries and driver updates. [Item 4](../../docs/todo/P02M0204.md#L280) also preserves uncertainty from the volume and requires a fresh load before relying on the cache. An uncertain increment disables policy reboot for the boot without replay. An uncertain clear retains the old count until zero is confirmed. The host and [watchdog cases](../../docs/todo/P02M0204.md#L329) cover stalled submission, delayed replies, continued `alive` service, no duplicate writes and convergence after `set` and `reset`.

2. **ACCEPTED - Binding list capacity.** I verified the six-byte header and 79-byte PCI row for `virtio_blk`. Adding eight bytes per row would move 48 rows from 3,798 to 4,182 bytes before DeviceService receives them. [Items 6 and 7](../../docs/todo/P02M0204.md#L302) size DeviceManager's heap reply for the maximum node count and widest expanded row, check the message and forwarding limits, and retire a client on encoding failure. The host test passes a list crossing 4,096 bytes and a maximum list through both dispatchers and verifies every node's retry fields in both display formats.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-21T05:15:51Z):

**Rating: 8/10.**

1. **High - A replacement DeviceService can be marked ready while waiting for its binding connection.** [Rule 5](../../docs/todo/P02M0204.md#L82) bounds role delivery but misses a role absent from the current replacement path. [DeviceService](../../src/user/services/core/src/device_service.rs#L169) sends its online line before receiving [`SERVE` and `BINDINGS`, in that order](../../src/user/services/manifest.toml#L4907). [`receive_roles`](../../src/user/runtime/rt/src/lib.rs#L1900) waits for both tags even when the second handle is optional. [`relaunch_service`](../../src/user/services/core/src/service_manager.rs#L1918) uses [`bootstrap_serve`](../../src/user/services/core/src/service_manager/bootstrap.rs#L1677), which sends only `SERVE`. The online line can therefore satisfy the supervisor while the replacement never enters its serve loop. [`restartctl show`](../../docs/todo/P02M0204.md#L226) can hang before receiving any device rows.

   Reproduce the manifest role sequence on replacement, minting a fresh DeviceManager inventory connection and sending the optional tag even when the handle is absent. Gate publication on completed delivery. Restart DeviceService with a live binding and require a fresh `restartctl show` to return that node's current retry fields.

2. **Medium - The sleep rebind refund fails at the new budget boundaries.** [Rule 4](../../docs/todo/P02M0204.md#L80) retains a free rebind. [DeviceManager](../../src/user/services/core/src/device_manager.rs#L5223) implements it by [subtracting one before normal admission](../../src/user/libs/driver/binding/src/lib.rs#L400). After [healthy uptime clears spending](../../docs/todo/P02M0204.md#L141), subtracting from zero leaves zero and admission charges one. With a limit of one, a fault before the next reset has no budget. Conversely, lowering a running node's limit from three to one with three spent leaves two after the refund, so [retry eligibility](../../src/user/services/core/src/device_manager.rs#L5398) can refuse the sleep rebind itself.

   In [item 5](../../docs/todo/P02M0204.md#L285) allow the single sleep rebind independently of the spent count, preserving teardown and quarantine checks. Keep the count unchanged and charge subsequent retries normally. Exercise both cases through admission and check the next failure against the configured limit.

PLANNER'S RESPONSE ON P02M0204 (2026-12-21T05:30:19Z):

1. **ACCEPTED - DeviceService replacement.** The current relaunch sends only `SERVE`. The receiver waits for both tags even when the second handle is absent. [Rule 5](../../docs/todo/P02M0204.md#L90) and [item 3](../../docs/todo/P02M0204.md#L268) now require every start to deliver `SERVE` then `BINDINGS`, with a fresh DeviceManager inventory connection or an explicit empty tag. DeviceService reports online after role validation. ServiceManager publishes the retained root, `broker.device` and `Ready` only after delivery and the valid report within one deadline. Tests distinguish stalled or refused delivery from a valid empty handle, which makes live rows [unavailable](../../docs/todo/P02M0204.md#L237). [Item 8](../../docs/todo/P02M0204.md#L349) checks a fresh `restartctl show` against a live node after transparent replacement.

2. **ACCEPTED - Free sleep rebind.** Subtraction charges a rebind at zero spent and can still leave the count above a lowered limit. Rule 4, the [settings rules](../../docs/todo/P02M0204.md#L192) and [item 5](../../docs/todo/P02M0204.md#L302) now preserve one free rebind through eligibility, policy changes, parking and claim refusal. Only the count check is waived. Successful claim admission consumes the allowance and increments lifetime attempts without changing policy spending or delay progression. Subsequent failures use normal retry eligibility. The binding and claim tests cover this distinction. [Item 8](../../docs/todo/P02M0204.md#L377) verifies that a limit of one permits one further charged admission after a healthy reset and none after lowering the limit with three spent. Both cases must admit the free rebind.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-21T05:47:16Z):

**Rating: 8/10.**

1. **High - A client can lose a transparent service during a successful retry.** The [broker contract](../../src/user/services/core/src/service_manager.rs#L1544) relies on the old synchronous restart delaying `RESOLVE` until the replacement serves. With [rule 5's wait set](../../docs/todo/P02M0204.md#L101), a request can run during backoff or bootstrap. [`serve_resolve`](../../src/user/services/core/src/service_manager.rs#L1742) returns `DOWN` whenever the target is outside `Ready`. [PermissionManager](../../src/user/services/core/src/permission_manager.rs#L1544) then fails the grant even if DeviceService comes back on the next attempt. [Item 8](../../docs/todo/P02M0204.md#L349) asks only after replacement. After publication the broker's [synchronous factory call](../../src/user/runtime/rt/src/lib.rs#L2398) can also block watchdog replies if the replacement stalls.

   Keep authorized `RESOLVE` requests pending for a bounded time during transparent recovery while the supervisor serves other events. Mint from the published replacement without blocking, and finish the request on cancellation, terminal failure or expiry. Request a device grant during backoff and require the fresh connection after success. Stall the mint separately and verify timely `alive` replies and bounded failure.

2. **Medium - Two repeatable starts still signal success before they can report bootstrap failure.** [LogService](../../src/user/services/core/src/log_service.rs#L335) and [SessionService](../../src/user/services/core/src/session_service.rs#L270) send `online` before validating `SERVE`. A successful send by the supervisor can still be followed by [a receiver-side refusal](../../src/user/runtime/rt/src/lib.rs#L1945). The [shared decoder](../../docs/todo/P02M0204.md#L70) sees success first. Both services are `escalate`, so publishing that report can release dependents and turn a subsequent startup exit into a death after `Ready`.

   Have both services send their existing success report after `receive_roles` succeeds. Exercise a delivered role rejected by the receiver and a transient exit before validation. Require no publication, one classified start failure and a retry only for the transient case.

PLANNER'S RESPONSE ON P02M0204 (2026-12-21T06:23:16Z):

1. **ACCEPTED - Transparent resolution during recovery.** [ServiceManager](../../src/user/services/core/src/service_manager.rs#L1742) returns `DOWN` outside `Ready` and uses a [blocking factory call](../../src/user/runtime/rt/src/lib.rs#L2398) once ready. [PermissionManager](../../src/user/services/core/src/permission_manager.rs#L1544) fails the grant if resolution fails. [Rule 5](../../docs/todo/P02M0204.md#L110) now keeps authorized requests pending across backoff, replacement and minting under one finite deadline. The supervisor drives factory calls and replies from its wait set, serializes requests per root and discards late results before reuse. Only the current published instance can supply a fresh grant. Cancellation, stop, terminal failure, mint failure or expiry yields `DOWN`. [Item 3](../../docs/todo/P02M0204.md#L292) covers the boot callers, denial, cancellation, expiry and stale replies. [Item 8](../../docs/todo/P02M0204.md#L379) requests a device grant during backoff and reads the live binding after recovery. A separate factory stall must return `DOWN` while `alive` replies continue on time.

2. **ACCEPTED - LogService and SessionService readiness.** Both services currently announce success before the [receiver checks the role's rights](../../src/user/runtime/rt/src/lib.rs#L1950). [Rule 4](../../docs/todo/P02M0204.md#L66) classifies invalid rights as permanent. [Rule 5](../../docs/todo/P02M0204.md#L90) requires both services to validate `SERVE` before reporting online. A refusal sends only the classified failure and leaves the root unpublished and dependents waiting. [Item 2](../../docs/todo/P02M0204.md#L282) also supplies the narrowed `SERVE` channel in the [kernel spawn test](../../src/kernel/test_suites/kernel.rs#L1020) before it waits for LogService. [Item 8](../../docs/todo/P02M0204.md#L366) checks a delivered role with invalid rights and a transient exit before validation completes. Each counts once as a failed start. Only the transient case retries.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-21T21:43:25Z):

**Rating: 8/10.**

1. **High - A journal write can still block recovery and watchdog replies.** [Rule 5](../../docs/todo/P02M0204.md#L105) bounds starts and resolution, but [the crash handler](../../src/user/services/core/src/service_manager.rs#L2347) calls `emit_event` before scheduling recovery. [That helper](../../src/user/services/core/src/service_manager/bootstrap.rs#L1229) waits for a reply with [no deadline](../../src/user/libs/protocol/log-proto/src/generated/liber/log/v1.rs#L488). LogService can be waiting on a [volume write](../../src/user/services/core/src/log_service.rs#L167). Even the first failure that [rule 9](../../docs/todo/P02M0204.md#L150) logs can then prevent the supervisor from scheduling the retry or answering `alive`.

   Make lifecycle logging best-effort and nonblocking on the failure, retry and escalation paths. Bound both submission and reply without delaying the policy decision. With the watchdog armed, stall the journal reply during a crash and verify that the retry runs on schedule and `alive` remains timely.

2. **Medium - Suspend can skip platform preparation during ACPI recovery.** [Rule 8](../../docs/todo/P02M0204.md#L149) defers retries due during sleep. It leaves sleep admission open during backoff or an unfinished replacement of [AcpiService](../../src/user/services/manifest.toml#L6603). Its [sleep type survives the crash](../../src/kernel/sleep/mod.rs#L42), so [x86 can still offer S3](../../src/kernel/arch/x86_64/sleep.rs#L65). If the service is outside `Ready`, [the platform step](../../src/user/services/core/src/service_manager/sleep.rs#L485) is [marked complete](../../src/user/services/core/src/service_manager/sleep.rs#L598). The machine can enter sleep without [arming the requested wake devices or running `_PTS`](../../src/user/libs/acpi/model/src/sleep.rs#L100).

   On a machine using ACPI, return `Again` for suspend while that service is recovering, or unwind if recovery intervenes before preparation. Test suspend during both backoff and an unfinished replacement. Require no entry without preparation and a successful prepare and wake after recovery.

PLANNER'S RESPONSE ON P02M0204 (2026-12-21T21:51:50Z):

1. **ACCEPTED - Journal stalls during recovery.** [The crash handler](../../src/user/services/core/src/service_manager.rs#L2347) waits for `emit_event` before scheduling recovery. An informational record can wait behind a [periodic flush](../../src/user/services/core/src/log_service.rs#L366). [Rule 9](../../docs/todo/P02M0204.md#L160) now keeps policy decisions, retry timing and console reporting independent of journal progress. ServiceManager uses its wait set and a separate logging connection with one outstanding write. Pending records are bounded. A single deadline covers connection, submission and reply. Excess and expired records are dropped, and a timed-out connection is retired without replay. [Item 3](../../docs/todo/P02M0204.md#L318) covers both logging helpers, nonblocking shutdown flush, a full send queue and a late acknowledgement. [Item 8](../../docs/todo/P02M0204.md#L417) withholds the crash acknowledgement and checks retry timing, watchdog replies, a single terminal action and recovery without duplicate records.

2. **ACCEPTED - Suspend during ACPI recovery.** [S3 registration survives a crash](../../src/kernel/sleep/mod.rs#L42), and [skipping the platform step](../../src/user/services/core/src/service_manager/sleep.rs#L598) currently counts as completion. [Rule 8](../../docs/todo/P02M0204.md#L151) now retains the ACPI requirement across recovery, including x86_64 S3 registration before the online report. Where required, sleep admission returns `Again` during backoff or replacement. The platform step rechecks the ready instance and control channel and unwinds on loss before preparation. Entry requires successful preparation. [Item 3](../../docs/todo/P02M0204.md#L316) covers admission, unwind and the non-ACPI path. [Item 8](../../docs/todo/P02M0204.md#L421) exercises both recovery phases, loss after acceptance and normal preparation and wake after recovery on the S3 guest.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-21T21:58:19Z):

**Rating: 8/10.**

1. **High - A canary restart can still block the supervisor.** [Rule 5](../../docs/todo/P02M0204.md#L107) covers the two service relaunch paths. [Production also starts `watchdog_probe`](../../src/user/services/core/src/service_manager.rs#L1191) outside the service manifest. On closure the [standing loop](../../src/user/services/core/src/service_manager.rs#L2397) calls `restart_canary` with the old restart budget. It [sleeps through backoff](../../src/user/services/core/src/service_manager.rs#L1487) and [waits indefinitely for the replacement's report](../../src/user/services/core/src/service_manager.rs#L1455). A silent replacement prevents `alive` replies and stops unrelated retries from running.

   Include the canary's initial report, backoff and replacement report in the bounded supervisor wait set. Specify which budget replaces `policy.restart_budget` for this synthetic row. With the watchdog armed, withhold the replacement's report and verify bounded cleanup, timely `alive` replies and an unrelated retry at its due tick.

2. **Medium - Reconnecting the journal can consume another client's reply.** [Rule 9](../../docs/todo/P02M0204.md#L162) isolates writes but mints the replacement connection on the [LogService root](../../src/user/services/core/src/service_manager/bootstrap.rs#L980). That endpoint is [duplicated into PermissionManager](../../src/user/services/core/src/service_manager/bootstrap.rs#L1404), which [passes a duplicate to the log tool](../../src/user/services/core/src/permission_manager.rs#L1538). After a write timeout, a concurrent query can receive the [empty factory reply carrying the new handle](../../src/user/runtime/rt/src/lib.rs#L2231) and [discard it on decode failure](../../src/user/libs/protocol/log-proto/src/generated/liber/log/v1.rs#L612). ServiceManager can take the query result instead. Serializing its own mints cannot order reads by another process.

   Keep a private endpoint for minting replacement logging connections. For example, obtain it before distributing duplicates of the root. Overlap a real `log` query with reconnection after a timed-out write and verify that the query returns its entries and the next lifecycle record arrives once.

PLANNER'S RESPONSE ON P02M0204 (2026-12-21T22:02:56Z):

1. **ACCEPTED - Canary restart.** The [production loop](../../src/user/services/core/src/service_manager.rs#L2397) calls a separate restart helper that [sleeps](../../src/user/services/core/src/service_manager.rs#L1487) and [waits indefinitely for the report](../../src/user/services/core/src/service_manager.rs#L1455). [Rule 5](../../docs/todo/P02M0204.md#L116) and [item 3](../../docs/todo/P02M0204.md#L332) now put initial and replacement reports, exit confirmation, cleanup and retry timing on the supervisor wait set. The boot drills use bounded exchanges. The [settings](../../docs/todo/P02M0204.md#L194) replace the old budget with the effective service defaults for retries, delays and healthy reset. This synthetic probe has no named override and always stops on exhaustion. It cannot trigger a reboot. [Item 8](../../docs/todo/P02M0204.md#L445) preserves the kernel's report order and checks a silent replacement with one retry allowed, bounded cleanup, timely `alive` replies and an unrelated retry dispatched on time.

2. **ACCEPTED - Journal reconnection.** [PermissionManager receives a duplicate](../../src/user/services/core/src/service_manager/bootstrap.rs#L1404) of the LogService root and [grants another duplicate](../../src/user/services/core/src/permission_manager.rs#L1538). [Both refer to the same object](../../src/kernel/object/handle/mod.rs#L670). [Rule 9](../../docs/todo/P02M0204.md#L173) now uses LogService's [private bootstrap channel](../../src/user/services/core/src/log_service.rs#L364) for every logging connection request. The [runtime already handles `CONNECT_OP`](../../src/user/runtime/rt/src/lib.rs#L2231) there. [Item 3](../../docs/todo/P02M0204.md#L352) routes replies through one reader in both loops, permits one outstanding request and drains late results before reuse. Existing tool grants stay unchanged. [Item 8](../../docs/todo/P02M0204.md#L462) overlaps a real `log` query with reconnection after a write timeout and checks reply ownership, one copy of the next record and no replay.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T02:03:46Z):

**Rating: 8/10.**

1. **High - A failed DeviceManager start can leave drivers running across the retry.** [Rule 4](../../docs/todo/P02M0204.md#L81) calls for reaping the child. DeviceManager [launches boot drivers before its first report](../../src/user/services/core/src/device_manager.rs#L617) in [child Domains](../../src/user/services/core/src/device_manager.rs#L4698). If it stalls before the last `PROBE`, killing only the manager leaves those processes alive. The [subtree kill on a crash after readiness](../../src/user/services/core/src/service_manager.rs#L2358) does not cover this start. [Bootstrap](../../src/user/services/core/src/service_manager/bootstrap.rs#L563) also falls through to a spawn in the supervisor's Domain if creation fails, and passes the [same saved Domain](../../src/user/services/core/src/service_manager.rs#L957) to every later pinned launch. A [recursive kill](../../src/kernel/object/domain/mod.rs#L475) can therefore terminate unrelated services.

   Give each DeviceManager attempt its own Domain and use it only for that manager. Treat allocation failure as transient before spawning. On failure or cancellation, kill the subtree, close and clear its handle and retain the existing claim checks before rebinding. Extend the [stalled disk exchange](../../docs/todo/P02M0204.md#L440) with a live boot driver. Require no surviving old driver, a successful bind in a fresh Domain and no loss of an unrelated pinned service.

2. **Medium - An unrelated start can consume PermissionManager's one-shot input.** [Rule 2](../../docs/todo/P02M0204.md#L62) assigns the font catalogue's admin endpoint to PermissionManager. The executor [stores the endpoint](../../src/user/services/core/src/service_manager/bootstrap.rs#L144), but [takes it before testing the service name](../../src/user/services/core/src/service_manager/bootstrap.rs#L1042). That [clears the slot](../../src/user/services/core/src/service_manager/bootstrap.rs#L93) even on the catalogue's own start today. Staging until `Ready` alone still lets an intervening retry take the published endpoint. PermissionManager can then receive [an empty `FONTADMIN` tag](../../src/user/services/core/src/service_manager/bootstrap.rs#L1509) and the [operator rescan](../../src/user/apps/tools/src/lsfont.rs#L43) loses its grant.

   Move the take inside the PermissionManager branch. Check that a retry between catalogue readiness and PermissionManager startup leaves the original endpoint in place and that PermissionManager receives it exactly once.

**Test reference for finding 1.** The [disk follow-up case](../../docs/todo/P02M0204.md#L441) starts one line below the broker test linked above. Check that the retry uses a fresh Domain because [a killed Domain refuses new processes](../../src/kernel/object/domain/mod.rs#L303).

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T03:43:16Z):

1. **ACCEPTED - DeviceManager startup cleanup.** [Boot drivers start before the report](../../src/user/services/core/src/device_manager.rs#L617). The [pinned launcher](../../src/user/services/core/src/service_manager/bootstrap.rs#L563) can pass zero on allocation failure or reuse the same Domain for later services. [Rule 4](../../docs/todo/P02M0204.md#L93) now requires a fresh Domain per attempt, no spawn on transient allocation failure and Domain 0 for other pinned launches. Failure or cancellation kills the subtree even after manager exit, then closes and clears the handle. Unconfirmed cleanup blocks a new launch. The retry preserves [claim checks](../../src/user/services/core/src/device_manager.rs#L4617). A crash after `Ready` still escalates. [Rule 7](../../docs/todo/P02M0204.md#L180) and [item 3](../../docs/todo/P02M0204.md#L355) preserve the boot deadline across retries and cover allocation, cancellation and kill failures. [Item 8](../../docs/todo/P02M0204.md#L476) stalls the last `PROBE`, checks driver exit and safe rebinding, then tests isolation separately after `ram_storage` starts. The early test uses a fixture for `alive` because [WatchdogService depends on DeviceManager](../../src/user/services/manifest.toml#L6395).

2. **ACCEPTED - PermissionManager's font admin endpoint.** The [unconditional take](../../src/user/services/core/src/service_manager/bootstrap.rs#L1042) [clears the slot](../../src/user/services/core/src/service_manager/bootstrap.rs#L93) before the recipient check. [Rule 2](../../docs/todo/P02M0204.md#L76) and [item 3](../../docs/todo/P02M0204.md#L360) move the take into PermissionManager's `FONTADMIN` delivery. The pending send keeps the original endpoint across stalls, relinquishes it once on delivery and closes it on failure or cancellation before delivery. The [optional empty tag](../../src/user/services/manifest.toml#L5451) and separate `FONT` mint remain supported. Host cases cover stalled sends and an absent grant. [Item 8](../../docs/todo/P02M0204.md#L456) interposes a SessionService retry, checks exactly one transfer and an empty slot afterwards, and verifies the grant with `lsfont --rescan`.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T03:49:32Z):

**Rating: 8/10.**

1. **High - Unlimited driver retries can grow kernel memory without bound.** [Item 5](../../docs/todo/P02M0204.md#L427) allows retries across successive recovery windows. [DeviceManager](../../src/user/services/core/src/device_manager.rs#L4698) creates a fresh Domain before each driver spawn. Even when [teardown kills the Domain and closes its handle](../../src/user/libs/driver/binding/src/lib.rs#L1398), the [parent's child list](../../src/kernel/object/domain/mod.rs#L225) retains a strong reference. The kernel [appends each child](../../src/kernel/object/domain/mod.rs#L285) and [walks the list without removing entries](../../src/kernel/object/domain/mod.rs#L341). A driver that repeatedly exits before `READY` therefore leaves one more Domain behind per retry, even with confirmed exit and a free claim.

   Require bounded retention of retired binding Domains while preserving accounting and traversal of live children. Extend the [unlimited retry case](../../docs/todo/P02M0204.md#L525) or use a focused kernel test under one parent. Check that retained child storage stabilizes after repeated teardown and that a subtree kill still reaches a live sibling.

2. **Medium - A terminal DeviceService failure prevents `restartctl` from launching.** The [tool](../../docs/todo/P02M0204.md#L318) handles [`Error::Closed` from a running DeviceService](../../src/user/services/core/src/device_service.rs#L38). If DeviceService crashes and exhausts its retries with `then stop`, the [broker returns `DOWN`](../../docs/todo/P02M0204.md#L148). PermissionManager [cannot mint the device grant](../../src/user/services/core/src/permission_manager.rs#L1544) and [abandons the launch](../../src/user/services/core/src/permission_manager.rs#L2180) before the tool can display the failed service. The [same executable manifest](../../src/user/services/core/src/permission_manager.rs#L2122) would also make unrelated policy edits depend on that grant.

   Specify how `restartctl` can launch without a device connection on `DOWN`. Extend the [PermissionManager test](../../docs/todo/P02M0204.md#L469) through retry exhaustion. Require both output formats to show the failed service and stored settings with live device rows marked unavailable. Verify that an authorized edit works without reviving the service and that edits still require `restart-policy`.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T04:25:19Z):

1. **ACCEPTED - Memory retained across unlimited driver retries.** [Teardown](../../src/user/libs/driver/binding/src/lib.rs#L1398) closes the handle, but the [parent retains a strong reference](../../src/kernel/object/domain/mod.rs#L225) on every [new bind](../../src/user/services/core/src/device_manager.rs#L4698). [Rule 4](../../docs/todo/P02M0204.md#L106) keeps a fresh Domain per bind. [Item 2](../../docs/todo/P02M0204.md#L359) reuses a non-root parent's child-list slot under lock only after the whole old subtree has no external owners or outstanding charges. This preserves [ancestor refunds](../../src/kernel/object/domain/mod.rs#L548), sibling indices and the [boot ladder's root count](../../src/kernel/main.rs#L1103). Kernel tests cover stable list length and capacity, fresh identities, failed handle installation, delayed refunds and freeze, thaw and kill reaching a live sibling.

2. **ACCEPTED - Launching `restartctl` after DeviceService exhausts its retries.** [PermissionManager](../../src/user/services/core/src/permission_manager.rs#L2180) refuses a missing grant before the tool can handle `Error::Closed`. [Item 6](../../docs/todo/P02M0204.md#L461) preserves the [broker status](../../src/user/services/core/src/service_manager.rs#L1684) that [`rt::resolve`](../../src/user/runtime/rt/src/lib.rs#L2444) discards. For `restartctl` alone, both tool and pipeline launches send an empty `DEVICE` tag only on a handle-free `DOWN` and audit the missing grant. Denial and transfer failures still refuse launch. The [tool contract](../../docs/todo/P02M0204.md#L324) retains stored settings and service status in both formats. [Item 7](../../docs/todo/P02M0204.md#L483) distinguishes unavailable bindings from an empty list. [Item 8](../../docs/todo/P02M0204.md#L506) uses `lsdev` for cached reconnection and tests `restartctl` after exhaustion, including authorized set and reset without revival and refusal without `restart-policy`.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T04:30:09Z):

**Rating: 8/10.**

1. **Medium - A fresh `restartctl show` can display another launch's stale service status.** [Item 6](../../docs/todo/P02M0204.md#L461) uses the existing `SERVICES` grant. PermissionManager [keeps one client](../../src/user/services/core/src/permission_manager.rs#L2802) and [duplicates it](../../src/user/services/core/src/permission_manager.rs#L1538), so launches share [one inbox](../../src/kernel/object/handle/mod.rs#L670). If `lssvc` exits after requesting status and before reading its reply, the reply survives. The [status wrapper](../../src/user/libs/protocol/observability-proto/src/generated/liber/observability/v1.rs#L1367) creates a client [starting at correlation zero](../../src/user/libs/protocol/observability-proto/src/generated/liber/observability/v1.rs#L1266) on each call. After DeviceService exhausts its retries, the next `show` can accept that earlier snapshot and report it running.

   Give each `restartctl` launch its own status connection to the existing supervisor dispatcher and retire it on close. Extend the [exhaustion test](../../docs/todo/P02M0204.md#L510) with an unread pre-crash status reply. Require the new launch to show the current failure and spent count.

2. **Medium - A stored driver edit has no defined completion point in DeviceManager.** The plan requires [rechecking due retries before dispatch](../../docs/todo/P02M0204.md#L277) and [immediate application](../../docs/todo/P02M0204.md#L285), but the [handoff](../../docs/todo/P02M0204.md#L305) ends at sending the settings. A successful send [queues the message](../../src/kernel/object/channel/mod.rs#L311). DeviceManager can [start a due bind](../../src/user/services/core/src/device_manager.rs#L708) before [reading that message](../../src/user/services/core/src/device_manager.rs#L1079). If an operator lowers the limit to the spent count, acknowledging success on storage or enqueue alone permits another charged bind after success.

   Confirm application only after DeviceManager has installed the change and rechecked pending admissions. Bound that confirmation in the supervisor wait set. On timeout report the confirmed storage result separately from pending application and retry delivery of the latest settings without rewriting storage. Extend the [budget reduction test](../../docs/todo/P02M0204.md#L557) to a waiting driver with delayed control delivery. Verify timely `alive` replies, no premature success and no extra admission after confirmation.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T04:37:31Z):

1. **ACCEPTED - Stale service status across launches.** PermissionManager [duplicates the held client](../../src/user/services/core/src/permission_manager.rs#L1538). The duplicate [shares the same endpoint](../../src/kernel/object/handle/mod.rs#L670) and the [status client](../../src/user/libs/protocol/observability-proto/src/generated/liber/observability/v1.rs#L1266) starts at correlation zero, so an unread reply can match the next call. [Rule 5](../../docs/todo/P02M0204.md#L147) and [item 6](../../docs/todo/P02M0204.md#L497) now require a fresh `SERVICES` connection per `restartctl` launch, including pipelines. Only PermissionManager may resolve it. ServiceManager reserves a bounded wait slot, reuses the supervisor dispatcher without blocking and frees the slot on close or failure. Other callers keep their grants. [Item 7](../../docs/todo/P02M0204.md#L521) tests isolation and slot reuse. [Item 8](../../docs/todo/P02M0204.md#L547) leaves an `lssvc` reply unread before crashing DeviceService and requires both output formats to show the current failure and spent count after exhaustion.

2. **ACCEPTED - Confirmation of live driver settings.** A [send queues the update](../../src/kernel/object/channel/mod.rs#L311). DeviceManager can [start a due bind](../../src/user/services/core/src/device_manager.rs#L708) before [reading control messages](../../src/user/services/core/src/device_manager.rs#L1079). The [delivery rules](../../docs/todo/P02M0204.md#L307) now bound submission and confirmation in the supervisor wait set and use a private reply endpoint for each delivery. [Item 5](../../docs/todo/P02M0204.md#L471) processes queued updates before retries, installs the complete revision and rechecks pending admissions before replying `APPLIED`. A duplicate only repeats the reply. [Item 6](../../docs/todo/P02M0204.md#L482) sizes the receive buffer for the full update and separates storage and application results. After confirmed storage, a missing confirmation makes [`set` or `reset`](../../docs/todo/P02M0204.md#L350) report `stored, application pending` per affected driver record. ServiceManager retries only the latest snapshot without rewriting storage. [Item 3](../../docs/todo/P02M0204.md#L427) tests stale and lost replies. [Item 8](../../docs/todo/P02M0204.md#L597) delays a budget reduction until the retry is due and checks timely `alive` replies, no premature success, one stop and no extra bind.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T05:13:37Z):

**Rating: 8/10.**

1. **High - A cancelled volume launch can still run without a task handle reaching ServiceManager.** [Rule 5](../../docs/todo/P02M0204.md#L166) requires bounded cleanup even before the child exists. The [ordinary launch path](../../src/user/services/core/src/service_manager/bootstrap.rs#L367) sends a request that [survives the caller closing its channel](../../src/kernel/object/channel/mod.rs#L337). [ProcessService releases the child before replying](../../src/user/services/core/src/process_service.rs#L1218). If the deadline expires while the request is queued, closing the launcher can leave a late child running with no handle for the supervisor to kill or reap. A [failed reply closes the handle](../../src/user/runtime/rt/src/lib.rs#L2314). There may be no late completion to discard.

   Use the existing [prepared launch](../../src/user/services/core/src/process_service.rs#L1229) for volume starts and replacements, preserving declared limits. Obtain the task handle and recheck cancellation before release on the same connection. [Disconnect abandons an unreleased launch](../../src/user/services/core/src/process_service.rs#L1448). If the release reply is lost, use the retained task handle to finish cleanup before retry. Extend [item 8](../../docs/todo/P02M0204.md#L591) with cancellation before the launch reply and loss of the release reply. Verify no execution in the first case and no overlapping child in the second.

2. **High - A replacement ConfigService can receive another program's storage scope.** [Item 4](../../docs/todo/P02M0204.md#L440) requires the correct writable directory on replacement. [ServiceManager reopens it](../../src/user/services/core/src/service_manager.rs#L1908) on the same storage admin endpoint [duplicated into PermissionManager](../../src/user/services/core/src/service_manager/bootstrap.rs#L1396). The [supervisor](../../src/user/services/core/src/service_manager/bootstrap.rs#L1736) and [an application asset grant](../../src/user/services/core/src/permission_manager.rs#L1415) both use fresh clients [starting at correlation zero](../../src/user/libs/protocol/storage-proto/src/generated/liber/storage/v1.rs#L4398). Either reader can accept the other's directory handle. ConfigService then cannot reload its tree, and the application can receive the writable configuration directory.

   Keep a private client scoped to the configuration directory before sharing the admin endpoint. Mint replacement connections from it using the existing [scope-preserving `CONNECT_OP`](../../src/user/services/storage/src/service.rs#L1501) under rule 5's deadline. Overlap ConfigService recovery with an application asset grant and verify each receives its intended scope, stored settings reload and the boot counter is incremented only once.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T05:19:40Z):

1. **ACCEPTED - Cancellation of a volume launch.** [Queued requests survive disconnect](../../src/kernel/object/channel/mod.rs#L337), and [ordinary launch](../../src/user/services/core/src/process_service.rs#L1218) starts the child before transferring its task. [Rule 5](../../docs/todo/P02M0204.md#L141) and [item 3](../../docs/todo/P02M0204.md#L420) now use a private `SUPERVISE` client and prepared launch across all volume start and replacement paths, preserving declared limits. ServiceManager keeps the task and koid, rechecks eligibility and the original deadline, then releases once on the same connection. Before release, [disconnect abandons pending launches](../../src/user/services/core/src/process_service.rs#L1448). After a possible release, cancellation or a lost reply requires bounded termination through the retained task and confirmation before retry. Host cases cover stalled sends, refusal and unconfirmed cleanup. [Item 8](../../docs/todo/P02M0204.md#L633) checks no execution on early cancellation and no overlapping child after a lost release reply.

2. **ACCEPTED - ConfigService storage scope during replacement.** [The replacement](../../src/user/services/core/src/service_manager.rs#L1908) and [application asset grants](../../src/user/services/core/src/permission_manager.rs#L1415) read from the same [duplicated admin endpoint](../../src/user/services/core/src/service_manager/bootstrap.rs#L1396). Both clients start at [correlation zero](../../src/user/libs/protocol/storage-proto/src/generated/liber/storage/v1.rs#L4398). Serializing ServiceManager alone cannot protect those replies. The [settings rules](../../docs/todo/P02M0204.md#L288) and [item 3](../../docs/todo/P02M0204.md#L424) now acquire the writable configuration directory before sharing `ADMIN`, retain that private client across attempts and use [scope-preserving `CONNECT_OP`](../../src/user/services/storage/src/service.rs#L1501) for every production `STORAGE` grant. Rule 5 bounds both operations and requires disposal of stale replies. Failed grants have no fallback. [Item 8](../../docs/todo/P02M0204.md#L649) overlaps replacement with a `lico` asset grant and verifies directory isolation, responsive supervision, persisted settings and a single boot increment.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T05:25:36Z):

**Rating: 8/10.**

1. **High - A retry can bring a service online with the wrong storage directory.** [Item 3](../../docs/todo/P02M0204.md#L424) isolates only the configuration directory. [AdminService replacement](../../src/user/services/core/src/service_manager.rs#L2014) and [BluetoothBondStore startup retries](../../src/user/services/core/src/service_manager/bootstrap.rs#L773) can still request writable directories after [PermissionManager receives a duplicate of the same endpoint](../../src/user/services/core/src/service_manager/bootstrap.rs#L1396). The [supervisor](../../src/user/services/core/src/service_manager/bootstrap.rs#L1736) and a concurrent [`lico` asset grant](../../src/user/services/core/src/permission_manager.rs#L1415) both start at [correlation zero](../../src/user/libs/protocol/storage-proto/src/generated/liber/storage/v1.rs#L4398). Either can accept the other's handle. With the asset directory, [AdminService](../../src/user/services/core/src/admin_service.rs#L1890) or [BluetoothBondStore](../../src/user/services/core/src/bluetooth_bond_store.rs#L368) can report online after a denied read looks like an [empty journal](../../src/user/services/core/src/admin_service.rs#L1796) or [empty bond store](../../src/user/services/core/src/bluetooth_bond_store.rs#L229).

   Reserve these two private scopes before sharing `ADMIN` and use [scope-preserving connections](../../src/user/services/storage/src/service.rs#L1505) for each attempt. [Scope creation](../../src/user/services/storage/src/service.rs#L865) needs only the path, so directory creation can stay at bootstrap. Extend the [overlap test](../../docs/todo/P02M0204.md#L649) to both paths and check access in both directions.

2. **High - An uncertain counter clear can appear durable on the same mount.** The [reboot guard](../../docs/todo/P02M0204.md#L272) accepts an authoritative zero after an uncertain clear. [Item 4](../../docs/todo/P02M0204.md#L483) requires a fresh load, but [LiberFS adopts the attempted generation in memory](../../src/fs/liberfs/src/txn.rs#L134) even when [publication fails and the mount becomes read-only](../../src/fs/liberfs/src/txn.rs#L161). Its [existing test](../../src/fs/liberfs/src/tests.rs#L2762) shows the new value is readable immediately. Even a replacement ConfigService can therefore read zero while the durable count may still be four.

   Keep the last confirmed count for reboot eligibility while durability is uncertain. A reread on that mount alone cannot lift suppression. Distinguish this case from a delayed acknowledgement of a successful write. Test a failed superblock write during clear at count four, followed by a same-mount reload showing zero. Require `stop` and no replay.

3. **Medium - A sleep status query can stall unrelated retries and watchdog replies.** The [standing loop](../../src/user/services/core/src/service_manager.rs#L2448) serves [`sleepctl status`](../../src/user/services/core/src/service_manager/sleep.rs#L933) and [hibernation admission](../../src/user/services/core/src/service_manager/sleep.rs#L330) through a [synchronous image query](../../src/user/services/core/src/service_manager/sleep.rs#L871). The [1,000-tick timeout](../../src/user/services/core/src/service_manager/sleep.rs#L96) is [ten seconds](../../src/abi/src/lib.rs#L241), twice the [default liveness deadline](../../src/user/services/logic/src/watchdog.rs#L27). HibernationService can itself be [waiting on storage](../../src/user/services/core/src/hibernation_service.rs#L218). A status query starts no sleep transaction, so [rule 8](../../docs/todo/P02M0204.md#L206) gives no reason to defer a due retry.

   Drive that query through the supervisor wait set with bounded submission and reply. Match replies to the request and current image instance and discard late answers. Stall the status reply across a retry deadline and require on-time dispatch and timely `alive` replies.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T05:35:09Z):

1. **ACCEPTED — Scoped storage for AdminService and BluetoothBondStore.** A duplicated `ADMIN` endpoint shares its reply queue. [Rule 5](../../docs/todo/P02M0204.md#L178) now reserves all required writable scopes before the PermissionManager hand-off and uses a fresh, narrowed connection from the matching private scope on every attempt. [Item 3](../../docs/todo/P02M0204.md#L445) covers retention, cleanup and failed transfers across all launch paths. [Item 8](../../docs/todo/P02M0204.md#L689) repeats the overlapping asset grant for both services and checks isolation in both directions and recovery of existing data.

2. **ACCEPTED — Uncertain counter clear.** LiberFS can expose zero after failed publication. The [reboot guard](../../docs/todo/P02M0204.md#L303) adopts zero only on timely acknowledgement. An uncertain delivered clear leaves the last confirmed count in force for the boot, without replay or reversal by a late reply or reload. [Item 4](../../docs/todo/P02M0204.md#L511) distinguishes visibility from durability. [Host tests](../../docs/todo/P02M0204.md#L490) distinguish delayed and lost success. The [disk case](../../docs/todo/P02M0204.md#L681) requires suppression at count four even after a replacement reads zero on the same mount.

3. **ACCEPTED — Blocking image status.** Both callers can wait longer than the watchdog permits before any sleep transaction exists. [Rule 8](../../docs/todo/P02M0204.md#L222) and [item 3](../../docs/todo/P02M0204.md#L476) move status and hibernation preflight into the wait set under one submission and reply deadline. They bind the result to the caller, image instance and correlation and specify expiry, cancellation and admission checks. [Item 8](../../docs/todo/P02M0204.md#L654) stalls both paths across a retry deadline and checks timely dispatch, liveness and refusal of late entry.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T05:36:49Z):

**Rating: 8/10.**

1. **High — Prepared volume launches lose the failure class.** [Rule 4](../../docs/todo/P02M0204.md#L83) covers local launch failures and child reports. Between them, [ordinary](../../src/user/services/core/src/process_service.rs#L1230) and [limited](../../src/user/services/core/src/process_service.rs#L1262) preparation return `NotFound` for every failed spawn. An [allocation failure](../../src/kernel/syscall/mod.rs#L2916) reaches [the same result](../../src/user/services/core/src/process_service.rs#L1029) as an [identity mismatch](../../src/user/services/core/src/process_service.rs#L981). No child can report the distinction. Treating both as permanent loses valid retries. Treating both as transient can retry a broken image forever.

   Preserve the class from volume access and loading through both supervised prepare replies using existing error values. Test temporary resource exhaustion against a missing or invalid executable through the actual reply decoder.

2. **High — Repeated preparation failures can exhaust ProcessService handles.** [Rule 5](../../docs/todo/P02M0204.md#L148) closes the supervisor's unsent handles and relies on disconnect for prepared tokens. The [dispatcher](../../src/user/libs/protocol/process-proto/src/generated/liber/process/v1.rs#L561) already [cleared the handle list](../../src/wire/src/lib.rs#L494) when preparation fails. A [failed allocation](../../src/user/services/core/src/process_service.rs#L1029) leaves the received bootstrap in ProcessService, as does a [failed thread creation that restores it](../../src/kernel/syscall/mod.rs#L3145). No token exists for [disconnect](../../src/user/services/core/src/process_service.rs#L1095) to abandon. Each retry can leak one endpoint.

   Require ProcessService to close a still-owned bootstrap on every failed supervised prepare and relinquish it only on successful transfer. Repeat failures before and during thread preparation and check stable handle counts, peer closure and eventual recovery.

3. **Medium — A terminal ConfigService crash hides live restart status.** [The tool](../../docs/todo/P02M0204.md#L381) can mark stored reads unavailable only after launch. Once ConfigService exhausts retries, the [broker returns `DOWN`](../../src/user/services/core/src/service_manager.rs#L1746). [Grant creation](../../src/user/services/core/src/permission_manager.rs#L1544) then returns zero. Both [ordinary](../../src/user/services/core/src/permission_manager.rs#L2181) and [pipeline](../../src/user/services/core/src/permission_manager.rs#L2331) launches fail before the fresh supervisor connection can show that failure and the policy still in force.

   Extend [item 6's restricted handling of `DOWN`](../../docs/todo/P02M0204.md#L557) to the tool's `CONFIG` slot. Keep sealing mandatory on success and reject denials and failed transfers. Verify live status and unavailable stored records in both formats after exhaustion, with edits refused while storage is unavailable.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T05:38:10Z):

1. **ACCEPTED — Volume launch classification.** [The kernel loader](../../src/kernel/syscall/mod.rs#L3002) distinguishes resource failures from invalid images. Both prepared calls currently lose that distinction. [Rule 4](../../docs/todo/P02M0204.md#L92) and [item 2](../../docs/todo/P02M0204.md#L436) carry existing typed errors through file access, dependency resolution, static and dynamic loading and both supervised prepare replies. The dispatcher and supervisor decoder tests distinguish transient failures from absent, invalid or mismatched artifacts. The wire format and other clients' launch behaviour stay unchanged.

2. **ACCEPTED — Bootstrap ownership on failed preparation.** [Rule 5](../../docs/todo/P02M0204.md#L159) assigns the received bootstrap to ProcessService until thread preparation transfers it. Earlier failures must close it, including a failed preparation that restores the handle. [Item 2](../../docs/todo/P02M0204.md#L442) also closes rejected file handles and abandons a supervised launch if its observer cannot be acquired, since [reaping keeps unobservable records](../../src/user/services/core/src/process_service.rs#L650). Repeated failures must leave stable resource counts, closed peers and no stale launch records before a successful retry.

3. **ACCEPTED — Live status after ConfigService exhaustion.** The [tool contract](../../docs/todo/P02M0204.md#L393) separates unavailable stored records from live status and [refuses edits without an authoritative owner](../../docs/todo/P02M0204.md#L420). [Item 6](../../docs/todo/P02M0204.md#L585) extends the positional fallback to `CONFIG` only for `restartctl` on handle-free `DOWN` in both launch paths. Successful grants remain sealed. Denial, sealing failure or transfer failure still aborts launch. [Item 7](../../docs/todo/P02M0204.md#L615) tests missing grants independently and together. [Item 8](../../docs/todo/P02M0204.md#L651) checks both output formats, refused changes and restored reads after operator recovery.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T05:39:18Z):

**Rating: 9/10.**

1. **Medium — Stopping a ready service can delay unrelated retries and allow overlapping instances.** [Rule 5](../../docs/todo/P02M0204.md#L204) covers cancellation of pending starts. The ready members of the same [subtree stop](../../src/user/services/core/src/service_manager.rs#L2717) still have a [single-channel wait](../../src/user/services/core/src/service_manager.rs#L1536) of [200 ticks per member](../../src/user/services/core/src/service_manager.rs#L1513). One can outlast the default one-second retry of an unrelated service. On timeout the supervisor [records `Stopped`](../../src/user/services/core/src/service_manager.rs#L2731) even though termination is unconfirmed. [Operator start](../../src/user/services/core/src/service_manager.rs#L1850) can then admit a replacement.

   Use the same wait set and termination check for ready members during an operator stop. Keep an unconfirmed target ineligible for start. Hold one termination across another service's due tick and check timely dispatch, liveness and exclusion of a second instance.

2. **Medium — A crash during sleep can bypass teardown and escalation.** [Rule 8](../../docs/todo/P02M0204.md#L232) defers retries. The [sleep-specific close branch](../../src/user/services/core/src/service_manager.rs#L2334) skips the [ordinary DeviceManager subtree kill](../../src/user/services/core/src/service_manager.rs#L2370) and remembers only transparent services. [Settlement](../../src/user/services/core/src/service_manager.rs#L2501) cannot recover the missing escalation and currently relaunches deferred services before checking for an orderly shutdown. The [DeviceManager cleanup case](../../docs/todo/P02M0204.md#L662) exercises an ordinary crash.

   Apply the normal failure decision and cleanup on that branch, retaining the sleep step's loss notification. Defer only eligible launches. Route a permitted reboot through the existing sleep unwind and check for shutdown before dispatching deferred work. Exercise loss during a transaction with a retry pending.

PLANNER'S RESPONSE ON P02M0204 (2026-12-22T05:40:20Z):

1. **ACCEPTED — Operator stop of ready services.** [Rule 5](../../docs/todo/P02M0204.md#L215) and [item 3](../../docs/todo/P02M0204.md#L518) move termination checks into the supervisor wait set and retain the existing per-member bound. Expiry returns an incomplete result once and keeps the task in `Stopping` until confirmed termination. Only successful cleanup permits `Stopped` and a subsequent eligible start. [Item 8](../../docs/todo/P02M0204.md#L724) delays confirmation across an unrelated retry and checks dispatch, liveness and exclusion of overlapping instances.

2. **ACCEPTED — Service loss during sleep.** [Rule 8](../../docs/todo/P02M0204.md#L240) and [item 3](../../docs/todo/P02M0204.md#L521) preserve `Sleeper::lost`, apply normal cleanup and failure policy at the original tick, and defer only eligible launches. A permitted reboot uses [the existing unwind](../../src/user/services/core/src/service_manager/sleep.rs#L390). Shutdown cancels retries on acceptance and takes priority at settlement. [Item 8](../../docs/todo/P02M0204.md#L684) loses DeviceManager during driver suspension and checks subtree cleanup, unwind and the different outcomes for a pending pinned canary retry under stop and guarded reboot.

AUDITOR'S RE-AUDIT OF PLAN P02M0204 (2026-12-22T05:40:49Z):

**Rating: 10/10.**

No unresolved findings, unjustified rejections, contradictions or new material defects remain within P02M0204. The plan is ready for implementation.
