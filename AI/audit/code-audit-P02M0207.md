# Code audit - P02M0207

IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0207 (2026-12-22T05:48:06Z):

Status of this record: FINAL for item 3 (2026-12-23) - implemented and verified, its guest gates included. The milestone
stays in progress: item 6, the sealed `./verify.sh --level L3`, was NOT PERFORMED, because it needs the owner's commit and
a fresh authorization. The owner put that run on hold on 2026-12-26, until the server's processor, which is probably
faulty, is replaced.

Scope of this pass: item 3 (reopened 2026-12-20). Items 1, 2, 4 and 5 were implemented earlier and are not touched.

**Implemented**

- `src/tools/check-tickless-idle.py`, `clock_levels`:
  - each side of a split is judged by every contiguous window of `LEVEL_COUNTS` counts wholly on it, from running maxima
    of the window minima (one over windows ending at a count, one over windows starting at it), so no window crosses the
    split and a side shorter than three counts has none. A side fails when a window's lowest offset is more than
    `CLOCK_READ_JITTER_MS` above the side's lowest;
  - the best rise is taken over the splits that pass on both sides; with none the trace is refused;
  - the boundary is the first split over ALL of them within the tolerance of that best rise, and it has to pass itself.
    (A rise never falls as the split moves later - the left minimum only falls, the right one only rises - so "within
    100 ms of the best" has one reading for the splits before it.)
  - `sleep_clock_gap` is unchanged: the pair selection around a torn count, the sequence, wire-order, silence, tick and
    size checks and the callers' margins are as they were.
- `LEVEL_CASES` in the same file: seventeen offset traces (nine accepted, eight refused) run by `clock_self_test` through
  `sleep_clock_gap`, and by `check-hibernate-ports.py`'s `self_test` through `across_the_time_off` with its own bounds. A
  refused case has to be refused BY the level check, not by a size check; an accepted one has to name count 6 (6 and 7)
  and 5000 ms.

**Reproduced on the code before the change** (`git show HEAD:` version of `clock_levels` over the same cases): seven wrong
answers - accepted `[0]*6+[5000]*3+[5200]*3+[5000]*3`, its form 101 ms high, `[0]*6+[5200]*3+[5000]*6`, a returning rise
before the sleep and one at the start; refused the traces with one and with two late final reads, whose split it had put
after counts 14 and 13.

**Verification**

- PASSED: `python3 src/tools/check-tickless-idle.py --self-test`, `python3 src/tools/check-system-suspend.py --self-test`,
  `python3 src/tools/check-hibernate-ports.py --self-test`.
- PASSED: replay of the kept traces through the old and the new check, same pair and same rise in each: four riscv64
  system-suspend traces (`unsupported`, `first`, `repeat`, and `first` of an earlier run), two x86_64 S3 traces, and the
  counters of four port hibernations (aarch64 and riscv64, sealed and in the clear) and three x86_64 ones.
- PASSED on the corrected tree, 2026-12-23, each at its first run, `./check.sh --gate NAME`:
  - `tickless-idle`, 1188 s: PASS on x86_64, aarch64 and riscv64. The suspend to idle: aarch64 between counts 38 and 39
    (monotonic +1201 ms, boot-time +6199 ms, the host measured 5005 ms), riscv64 between 57 and 58 (+1464, +6555, 5094).
  - `system-suspend-riscv64`, 1159 s: the unsupported firmware's fallback (59 to 60, +1458, +6586, 5131), the real SBI
    refusal's recovery, the suspend to idle under the firmware that offers it (60 to 61, +1319, +6555, 5239) and two RTC
    system resumes.
  - `hibernate-ports-aarch64`, 2484 s: sealed, counts 501 to 502, +13477 and +601477 ms; in the clear, 500 to 501, +13607 and
    +656607 ms.
  - `hibernate-ports-riscv64`, 4053 s: sealed, 500 to 501, +19602 and +1147602 ms; in the clear, 505 to 506, +19718 and
    +1167718 ms.
- NOT PERFORMED: item 6's sealed L3 run.
