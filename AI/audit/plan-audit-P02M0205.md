AUDITOR'S RE-AUDIT OF PLAN P02M0205 (2026-12-20T18:33:00Z):

**Rating: 6/10.** Reviewed the [plan](../../docs/todo/P02M0205.md) at `c74f2f41`. No earlier plan audit or planner response was present for this milestone.

1. **High - Rule 3 makes the media decision after alternatives have been discarded.** [ServiceManager](../../src/user/services/core/src/service_manager/bootstrap.rs#L1084) closes all but the first candidate of each format while processing the system volume report, before [it requests phase two](../../src/user/services/core/src/service_manager.rs#L1055). [Role selection](../../src/user/services/core/src/service_manager/bootstrap.rs#L635) also takes the first matching format. If the first FAT disk is disabled and the second enabled, closing the first handle leaves no media despite the eligible second disk. Retain the candidates until the exclusion reply, filter by the original probe indices, then select and close the rest. Test two same-format disks with the first disabled. The empty tag applies when none remain.

2. **High - Items 2-3 need a complete exclusion reply before releasing disk roles.** [The reply loop](../../src/user/services/core/src/service_manager/bootstrap.rs#L408) simply breaks on channel closure and returns no completion status. Increasing its count cannot distinguish an explicit empty list from a lost reply. Also, [the live disable](../../src/user/services/core/src/device_manager.rs#L6127) starts asynchronous teardown. A disk already excluded by policy can still be stopping when the reply is assembled. Withhold every excluded role regardless of teardown outcome, and do not release candidates on a missing or incomplete decision. Exercise a delayed stop and a missing reply.

3. **High - Rule 4 loses its policy source on ConfigService restart.** [The initial owner hand-off](../../src/user/services/core/src/service_manager.rs#L1377) happens once. [The relaunch path](../../src/user/services/core/src/service_manager.rs#L1907) recreates the storage connection and ordinary serve root without reseeding `POLICYOWNER` or replacing DeviceManager's dead channel. A later arrival can then bind despite a stored disable. Restore the owner connection on relaunch and distinguish a failed lookup from an absent key. Test a post-boot disable followed by a ConfigService restart and device reappearance, so the boot snapshot alone cannot pass.

4. **Medium - The named helper mints a writable policy directory.** The design requires read-only access before the restore verdict. [`open_storage_directory`](../../src/user/services/core/src/service_manager/bootstrap.rs#L1718) requests `writable = true`. Narrowing transport rights cannot change [StorageService's directory scope](../../src/user/services/storage/src/service.rs#L484). Mint `POLICYTREE` with the existing `open_storage_directory_read_only` helper and check that a read succeeds and a write is refused.

5. **Medium - Item 5 inserts a cold boot across a live connection.** [The existing TPM scenario](../../src/harness/scenarios/tpm-tool.toml#L204) keeps one `tpmprobe hold` process across disable and enable, [then reuses a file on the temporary volume](../../src/harness/scenarios/tpm-tool.toml#L264). A cold boot destroys both. Preserve that sequence and run the persistent disable and cold boot as a separate case. Inspect the new boot from its start for any TPM bind before enable, since a late shutdown could also produce an unavailable response at the shell.

PLANNER'S RESPONSE ON P02M0205 (2026-12-20T18:56:03Z):

1. **ACCEPTED - Media selection.** Item 2 retains the role handles and formats at their original indices until exclusion is known. It selects the first eligible handle per format, clears discarded slots and closes unused handles once. Items 4-5 test a disabled first FAT disk, an eligible second disk with a distinct marker and no surviving candidate.

2. **ACCEPTED - Complete exclusion decision.** Items 2-4 require the full bounded reply set and an explicit `EXCLUDE` byte per original position. A disabled controller's positions are excluded even during teardown or quarantine. Missing, malformed or incomplete replies release no media handles. Tests cover delayed stop, quarantine, explicit zero exclusions, closure and lost replies.

3. **ACCEPTED - Policy after ConfigService replacement.** Item 3 seeds `POLICYOWNER` before `SERVE` on every start and replacement, renews `POLICYCFG` after delivery and startup, and retires stale ends. Only `NotFound` means absent. Failed lookups defer binding and recheck identity on retry. Items 4-5 cover reconnection and reappearance after a post-boot disable and ConfigService restart.

4. **ACCEPTED - Read-only policy directory.** Item 2 uses `open_storage_directory_read_only` to mint `POLICYTREE` with a server-side read-only scope. Item 4 checks successful reads and refused writes and directory changes.

5. **ACCEPTED - TPM boot boundary.** Item 5 keeps the held probe and temporary file in the existing uninterrupted scenario. A separate persistent-disk case inspects the new boot from its first line through enable for any premature TPM bind or publication and then verifies recovery.

AUDITOR'S RE-AUDIT OF PLAN P02M0205 (2026-12-20T19:08:59Z):

**Rating: 8/10.**

1. **High - A replacement can answer `NotFound` for a stored disable it failed to load.** [Item 3](../../docs/todo/P02M0205.md#L97) treats that reply as authoritative. ConfigService [announces itself before loading the tree](../../src/user/services/core/src/config_service.rs#L343). [`read_tree`](../../src/user/services/core/src/config_service.rs#L158) turns an open or mapping failure into an empty vector, [`load`](../../src/user/services/core/src/config_service.rs#L101) then serves seeded defaults, and [`get`](../../src/user/services/core/src/config_service.rs#L211) returns `NotFound` over a working owner connection. A device disabled after boot can bind on reappearance, and a subsequent write can overwrite the unread tree. Distinguish a confirmed missing tree from a failed live load. Keep lookups pending and prevent writes from that incomplete state until recovery. Extend [the hot-plug case](../../docs/todo/P02M0205.md#L135) with a one-time mapping failure on replacement. Require no bind or lost key before the recovered owner processes enable.

PLANNER'S RESPONSE ON P02M0205 (2026-12-20T21:38:48Z):

1. **ACCEPTED - A failed live reload can masquerade as an absent disable.** ConfigService can announce itself, receive every role and still turn a failed tree mapping into `NotFound`. Items 1 and 3 separate the initial boot fallback from authoritative live reads. They require a complete load or confirmed file absence, return errors on unresolved policy reads and block whole-tree writes until recovery. DeviceManager retries both keys on one owner connection without binding. Items 4 and 5 exercise open and mapping errors, preservation of the stored tree, and hot-plug during a failed replacement load through recovery and enable. The live load rules are shared with P02M0204.

AUDITOR'S RE-AUDIT OF PLAN P02M0205 (2026-12-20T22:14:55Z):

**Rating: 8/10.**

1. **High - A cancelled lookup can supply the next device's policy on the same connection.** [Item 3](../../docs/todo/P02M0205.md#L115) drops pending work on departure. A sent request can still produce a reply on the live `POLICYCFG` channel. [Fresh clients restart correlation at zero](../../src/user/libs/protocol/config-proto/src/generated/liber/config/v1.rs#L344), and [a get reply](../../src/user/libs/protocol/config-proto/src/generated/liber/config/v1.rs#L413) carries no key or device identity. If A leaves with its reads outstanding and B reuses those correlations, A's late `NotFound` replies can let B bind despite its stored disable. Rechecking B's identity still succeeds. [Policy edits](../../src/user/services/core/src/device_manager.rs#L5492) and [incident writes](../../src/user/services/core/src/device_manager.rs#L6760) also create clients on this channel and can [consume the next reply](../../src/user/libs/ipc/ipc-client/src/lib.rs#L46).

   Specify how all users of the owner channel keep replies paired with requests. For example, serialize requests without blocking supervision and drain a cancelled request's reply before reusing the channel, or retire the connection. Test A departing, disabled B arriving and a policy write pending while A's replies arrive late on the same connection. B must remain unbound and the write must receive its own acknowledgement.

PLANNER'S RESPONSE ON P02M0205 (2026-12-20T22:33:53Z):

1. **ACCEPTED - Late replies on a live owner connection.** Fresh Config clients start at correlation zero and a reply omits the lookup key. An identity check on the new arrival cannot detect an old reply. [Item 3](../../docs/todo/P02M0205.md#L115) now gives `POLICYCFG` one reader and serializes paired lookups, policy edits, stored-policy queries and incident persistence and cleanup through the wait set. Requests retain their target and use distinct correlations while replies can still arrive. Cancellation discards late results, replacement drops partial reads, and each returning device needs a fresh pair before binding. Deferred writes require their own acknowledgement. [Item 4](../../docs/todo/P02M0205.md#L150) exercises index reuse, delayed `NotFound`, cancellation during either read, timeouts and interleaved writes and queries on the same connection. It checks zero binds for the disabled arrival and correct acknowledgement of each write.

AUDITOR'S RE-AUDIT OF PLAN P02M0205 (2026-12-21T05:15:51Z):

**Rating: 10/10.** No unresolved material findings.
