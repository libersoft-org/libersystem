# Code audit - P02M0207

IMPLEMENTER'S INITIAL IMPLEMENTATION ON P02M0207 (2026-12-22T05:48:06Z):

Scope of this pass: item 3 (reopened 2026-12-20). Items 1, 2, 4 and 5 were implemented earlier and are not touched. Item 6
needs the owner's commit and a fresh authorization for the sealed run.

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
- NOT YET RUN: the guest gates `tickless-idle`, `system-suspend-riscv64`, `hibernate-ports-aarch64` and
  `hibernate-ports-riscv64` on the corrected tree (they are emulated and wait for the end of the job).
