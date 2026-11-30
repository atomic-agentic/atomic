# SQLite journal append rate

Each reference-host append acquires the SQLite WAL write lock with
`BEGIN IMMEDIATE`. It checks the journal epoch and writes the entries in the
same transaction, then commits before returning. Writers to separate journals
still share the write lock when their journals live in one file.

The previous host inherited `synchronous=FULL`. SQLite synced the WAL on
each commit while holding the write lock. A one-connection loop with one
insert per transaction reached 29 and 30 commits/s at FULL (medians 30.665
and 26.981 ms). At NORMAL the same loop reached 7,226 and 2,152 commits/s
(both medians 0.006 ms). Other work on the machine made sync latency vary
throughout the measurements. SQLite's growing busy-handler poll intervals
also let a writer repeatedly miss the gap between commits. Several baseline
appends needed more than one five-second lock wait.

## Durability and lock acquisition

The reference host still uses WAL and now defaults to `synchronous: "normal"`.
Committed transactions survive a worker process crash. WAL recovery keeps
the database consistent after a system crash, although a system crash or
power loss can discard recent NORMAL commits. Set `synchronous: "full"` to
sync the WAL at each write commit.

With `write(op, { durable: true })`, a connection set to NORMAL switches to
FULL before the transaction and restores NORMAL after it ends. A FULL write
commit also persists the earlier committed history on the same file. Modules
must request FULL before acting on the outside world or acknowledging an
operator write.

`createBead`, `close`, signal `post`, operator `command`, the effect
module's dispatch claim and `answer` commit at FULL. Every other write
(claims, heartbeats, journal appends, snapshots, timers, signal delivery,
renderer commands, proposals, outcomes, holds and asks) commits at NORMAL.

Write acquisition now polls with a short randomized delay up to the same
five-second deadline. Only SQLite busy at `BEGIN IMMEDIATE` is retryable.
After acquiring the lock, the host runs the epoch check, write and commit
once. In explicit FULL mode with lock waiting enabled, the writer pauses
for a millisecond after a commit that takes at least two milliseconds.
That gap gives polling writers a chance to acquire the released lock.

## Measurements

The test directory was on XFS on an x86-64 Linux host with 24 logical CPUs
visible. Other heavy work ran on the host. Each run used separate worker
processes against one SQLite file. Each worker wrote 500 single-entry
appends under the epoch check. The shared case used one journal and epoch.
The other cases used one journal per worker. Timing started at the barrier
after all workers had opened the database and acquired their claims.
Append latencies include any retries. The retry count is the number of
times a worker retried after the host returned `unavailable`. The updated
worker retries only when it can identify a busy write acquisition.

| Configuration | Writers | Run | Appends/s | p50 (ms) | p99 (ms) | Max (ms) | Retries |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Before, FULL | 1 | 1 | 44 | 18.702 | 70.616 | 260.922 | 0 |
| Before, FULL | 1 | 2 | 83 | 9.051 | 138.183 | 334.906 | 0 |
| Before, FULL | 2 | 1 | 98 | 8.797 | 28.209 | 5,349.129 | 1 |
| Before, FULL | 2 | 2 | 73 | 9.033 | 113.828 | 5,014.916 | 0 |
| Before, FULL | 4 | 1 | 87 | 9.165 | 96.679 | 18,269.271 | 6 |
| Before, FULL | 4 | 2 | 38 | 28.739 | 1,161.596 | 14,386.186 | 10 |
| Before, FULL | 8 | 1 | 73 | 9.348 | 241.999 | 30,088.544 | 36 |
| Before, FULL | 8 | 2 | 35 | 32.930 | 2,602.125 | 32,739.447 | 41 |
| Before, FULL | 4 shared | 1 | 56 | 17.828 | 584.931 | 14,771.110 | 8 |
| Before, FULL | 4 shared | 2 | 45 | 17.064 | 229.434 | 36,814.710 | 14 |
| After, NORMAL | 1 | 1 | 6,994 | 0.018 | 0.118 | 37.236 | 0 |
| After, NORMAL | 1 | 2 | 8,743 | 0.018 | 0.135 | 28.848 | 0 |
| After, NORMAL | 2 | 1 | 10,084 | 0.018 | 0.111 | 41.272 | 0 |
| After, NORMAL | 2 | 2 | 7,753 | 0.018 | 0.326 | 31.423 | 0 |
| After, NORMAL | 4 | 1 | 10,997 | 0.019 | 0.145 | 44.661 | 0 |
| After, NORMAL | 4 | 2 | 14,889 | 0.019 | 0.216 | 51.183 | 0 |
| After, NORMAL | 8 | 1 | 15,265 | 0.019 | 5.539 | 67.509 | 0 |
| After, NORMAL | 8 | 2 | 24,919 | 0.019 | 2.634 | 36.645 | 0 |
| After, NORMAL | 4 shared | 1 | 11,525 | 0.018 | 0.243 | 46.571 | 0 |
| After, NORMAL | 4 shared | 2 | 18,404 | 0.019 | 0.119 | 34.639 | 0 |

The second eight-writer baseline timed out at 120 s. The table shows its
repeat with a longer fixture timeout and the same workload.

For the explicit FULL setting each of four writers made 200 appends.
Immediately before each run, a bare loop measured 120 FULL commits in the
same test directory. The FULL gate requires at least half that measured
rate and a maximum append latency of 2,000 ms. The default four-writer gate
requires at least 200 appends/s.

| Run | Bare FULL commits/s | Appends/s | p50 (ms) | p99 (ms) | Max (ms) | Retries |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 58 | 59 | 55.426 | 236.615 | 646.077 | 0 |
| 2 | 65 | 62 | 56.037 | 189.900 | 306.165 | 0 |

## Open questions

- Measure Postgres with durable commits and concurrent writers. Lock the
  journal's lease row during the epoch check and append, and measure separate
  journals and a shared journal independently.
- Measure the Rust host with graph and journal writes sharing the SQLite
  file. Apply the WAL settings consistently across connections and preserve
  FULL commits for effect dispatch and operator acknowledgements.
- Measure the gain from putting several entries in each commit while
  preserving epoch checks, entry ordering and each caller's result.
