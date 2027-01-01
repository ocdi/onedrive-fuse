# Filesystem benchmarks

## Local baseline · 1 January 2027

Pilvora 0.8.0 fetched **zero file content bytes** while listing 1,000 entries
and during the following five seconds of idle time in all three runs.
A 16 KiB read from a 1 GiB file fetched exactly 16 KiB. The first 32 video
seeks requested 2 MiB in total and fetched about 9 MiB including read-ahead.
Repeating those seeks fetched no more content.

These measurements cover a Linux FUSE mount backed by a private directory
on tmpfs. They cannot predict OneDrive latency, network usage or durable
disk performance. For a separate experiment showing how opening a folder
can trigger downloads, see [GNOME preview and indexing reads](https://github.com/ocdi/pilvora/blob/main/docs/gnome-reads.md).

## Results

Elapsed times show the median in milliseconds (minimum–maximum) across
three runs. Bytes are median file payloads read by Pilvora from the local
backend, including repeated ranges. A dash means unavailable. Each write
batch ends at acknowledgement (ack). The next row times a separate check
of the backing directory (verify).

| Workload | Phase | Local ms | Pilvora ms | Pilvora backend bytes |
| --- | --- | ---: | ---: | ---: |
| list_1000 | first | 0.235 (0.233–0.261) | 3.040 (3.017–3.070) | 0 |
| list_1000 | repeat | 0.080 (0.080–0.105) | 0.475 (0.471–0.506) | 0 |
| idle_5s | idle | 5,000.099 (5,000.089–5,000.175) | 5,000.089 (5,000.064–5,000.194) | 0 |
| preview_100 | first | 209.802 (207.559–211.578) | 269.040 (244.469–282.895) | 23,274,122 |
| read_16k | first | 0.018 (0.018–0.022) | 0.232 (0.157–0.277) | 16,384 |
| seek_32 | first | 0.330 (0.307–0.377) | 3.057 (2.975–4.850) | 9,438,747 |
| stream_64m | first | 7.001 (6.934–7.800) | 51.979 (39.964–68.898) | 67,108,864 |
| preview_100 | repeat | 203.541 (201.585–206.716) | 228.810 (226.572–244.060) | 0 |
| read_16k | repeat | 0.018 (0.017–0.019) | 0.174 (0.096–0.201) | 0 |
| seek_32 | repeat | 0.330 (0.299–0.332) | 0.731 (0.715–0.750) | 0 |
| stream_64m | repeat | 6.944 (6.870–7.048) | 16.060 (14.748–16.590) | 0 |
| write_1000 | ack | 6.470 (6.125–6.501) | 1,408.545 (848.434–1,569.338) | 0 |
| write_1000 | verify | 4.162 (3.866–4.281) | 4.903 (4.567–7.174) | 0 |
| save_20 | ack | 0.125 (0.116–0.126) | 64.816 (36.152–65.016) | 0 |
| save_20 | verify | 0.005 (0.005–0.006) | 0.029 (0.026–0.043) | 0 |
| rename_1000 | ack | 5.296 (4.956–5.390) | 2,911.340 (2,843.510–3,001.296) | 0 |
| rename_1000 | verify | 4.223 (4.195–4.244) | 4.550 (4.536–6.586) | 0 |
| mount | first | — | 11.209 (11.124–12.103) | 0 |

## Reproduce the run

From the repository root on Linux, use Python 3.10+ with Pillow, FFmpeg,
the Rust build dependencies, FUSE 3 and at least 2 GiB free in /tmp.
Use an ordinary user with FUSE access. Check the filesystem type before
comparing machines. A disk-backed /tmp can take much longer.

    cargo build --release --locked --bin pilvora --features local-bench
    python3 benchmarks/run.py --pilvora --runs 3 > baseline.json
    python3 benchmarks/summary.py < baseline.json
    python3 -m unittest discover -s benchmarks

Omit the build and `--pilvora` for a local-only control. Each repetition
creates its own private directory, home, mount, log and state. The runner
accepts no existing profile, mount or cloud target. Only the synthetic
backend is writable. Review JSON before sharing. Never post raw logs,
paths, credentials or sharing links.

The [raw samples](https://github.com/ocdi/pilvora/blob/main/benchmarks/results/local.json)
record client options, versions and host details. This run used an Intel
i9-13900K, 32 logical CPUs, 126,179 MiB RAM, Linux 7.3.0 x86-64,
Python 3.14.8, Pillow 12.3.0 and FFmpeg 8.1.2. Use matching encoders
for identical fixtures. The runner checks the video digest across runs.

## What the numbers cover

- The local control runs first on the generated files. Pilvora starts with
  empty client state, a 60-second listing TTL, synchronous writes and delta
  polling disabled. The OS page cache stays warm. Repeat uses the same mount.
  Readiness starts before launch and ends when a root listing shows the
  fixture folder, sampled every 10 ms.
- Listings include sorting and checking names. Previews decode 100 seeded
  640×480 JPEGs into 128×96 thumbnails with Pillow. No desktop is running
  against the fixture. Video seeks read 64 KiB at 32 seeded offsets in
  a 30-second MPEG-4 test clip. Sequential reads cover a separate 64 MiB
  file in 1 MiB blocks. Timings include byte checks. JSON `first_ms` measures
  through the first completed read, including open and any initial seek.
- Each of 1,000 new files and 20 revisions of a separate file uses a 4 KiB
  write, fsync and close. The rename batch moves all 1,000 names. Verification
  reads final bytes directly and checks for leftover names. This measures
  synchronous local persistence only. No cloud completion time is available.
- The optional build logs lengths of successful local content reads. Counts
  exclude metadata and uploads. Background activity can cross measurement
  boundaries and logging adds overhead. JSON includes process CPU time
  (client resolution in kernel ticks), cumulative peak RSS in KiB and net
  allocated state file growth in bytes. Runner peak includes fixture creation.
  Graph requests and wire traffic are unobserved.

## Slow requests and priority

**A new uncached read waited 1.20 seconds behind 24 other reads at
250 ms per operation.** Allowing five bulk reads at once cut that wait
to 251 ms. The bulk batch took 1.26 seconds instead of 1.01 seconds.
At 500 ms, the same trade-off was 501 ms instead of 2.46 seconds for
the new read, with the batch taking 2.51 seconds instead of 2.01 seconds.

Pilvora has six workers for ordinary range reads. A worker takes the
oldest queued request whose file is free. Cached window hits bypass the
queue. Directory refresh has its own priorities, with browsing ahead of
delta refresh, read-ahead and warming. In this test a cold listing stayed
near one backend delay even when all six range workers were busy.

The harness opens distinct 16 KiB files, warms one, releases the bulk
readers together, then submits a cached read, an uncached read and an empty
folder listing 50 ms later. Timings exclude file open. The harness limits
only the competing readers **before** submitting them to FUSE. A limit of
six keeps the backlog outside Pilvora, so the next free worker can serve
the new read. Five leaves one worker available immediately. A dash in
the limit column means unrestricted submission. Times are medians of
three runs with the cold minimum and maximum in parentheses.

## Parallel read timings

| Delay ms | Bulk reads | Bulk limit | Cached ms | Cold ms (range) | List ms | Batch ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 250 | 0 | — | 0.21 | 251 (251–252) | 252 | — |
| 250 | 4 | — | 0.41 | 252 (251–252) | 253 | 252 |
| 250 | 8 | — | 0.34 | 452 (452–455) | 253 | 504 |
| 250 | 24 | — | 0.42 | 1203 (1203–1205) | 253 | 1009 |
| 250 | 24 | 6 | 0.51 | 452 (451–452) | 252 | 1256 |
| 250 | 24 | 5 | 0.24 | 251 (251–252) | 253 | 1259 |
| 500 | 0 | — | 0.57 | 502 (501–502) | 503 | — |
| 500 | 4 | — | 0.48 | 502 (501–502) | 503 | 503 |
| 500 | 8 | — | 0.42 | 954 (952–955) | 503 | 1004 |
| 500 | 24 | — | 0.38 | 2455 (2455–2458) | 502 | 2010 |
| 500 | 24 | 6 | 0.36 | 951 (951–953) | 502 | 2506 |
| 500 | 24 | 5 | 0.34 | 501 (501–502) | 503 | 2512 |

A scheduling change would need to distinguish background reads from
interactive reads and keep both making progress. The experiment knows
which requests belong to the batch. Pilvora receives ordinary file reads
from both, and a single application can issue both kinds. The production
scheduler is unchanged. Batch size matters here because 24 files fit
exactly into four waves of six.

## Where the delays accumulated

These January 2027 runs used the local setup above. The benchmark build
sleeps once per instrumented local backend call. Calls can overlap.
Request counts record starts and content bytes record completed reads.
A local operation can correspond to several Graph calls or none. The
model omits bandwidth limits, retries, throttling, pagination and jitter.
Some suites ran concurrently on the same host.

- At 250 ms, listing 1,000 entries took 260 ms initially and 0.95 ms on
  repeat. A 16 KiB read took 252 ms. The 32 video seeks shared one full
  download (262 ms). Reading 64 MiB required 18 ranges and 4.66 seconds.
  Decoding 100 JPEGs serially took 26.32 seconds including one listing
  and 100 content reads.
- After a 2.5-second pause at the root, opening three 1,000-entry folders
  took 785 ms on demand and 244 ms with refresh enabled at 250 ms. At
  500 ms the totals were 1,533 ms and 1,143 ms. Refresh started seven
  listing calls at 250 ms versus four on demand, including the root and
  parent checks. Neither retrieved file contents. This compares polling
  and prefetch together (60-second polling versus disabled).
- Ten synchronous renames at 250 ms took 4.78 seconds, with ten moves
  and nine listings. Twenty synchronous saves took 5.06 seconds and 20
  uploads. In a separate offline mount, 20 saves to one pinned file took
  4.8 ms locally in the 250 ms series. After unmount, explicit sync and
  byte verification took 264 ms at 250 ms or 515 ms at 500 ms. Each
  delayed sync uploaded once. The backing file stayed unchanged until sync.

## Desktop downloads

Opening the photo folder in GNOME Files 51.0.1 with local thumbnails
enabled fetched all 100 JPEGs (23,274,122 bytes) in every run. With
thumbnails disabled, Files listed the folder and fetched **zero** file
bytes. At 250 ms, all 100 thumbnails appeared in the private cache in a
median 6.83 seconds (6.72–8.13), compared with 3.81 seconds (3.21–3.81)
without a delay. Files could request several images concurrently. The local
backend has no OneDrive thumbnail service.

LocalSearch alone also triggered downloads when the mount root was
explicitly indexed. With no delay it read all 100 JPEGs. At 250 ms it
started 62 content requests and completed 60 (13,963,989 bytes) during
the ten-second session in each run. This is a timed sample of an active
crawl. Disabling thumbnails alone cannot prevent these reads.

The desktop script needs GNOME Files, GTK 4 Broadway, dbus-run-session,
GSettings and LocalSearch 3.11.2 with the Tracker3 schemas and the miner
at `/usr/libexec/localsearch-3`. Each ten-second session uses a private
home, D-Bus, XDG directories and keyfile settings. Files runs against the
photo folder with indexing roots cleared. The harness polls thumbnail
files every 100 ms from session launch, including startup. This measures
cache population, not when pixels appeared on screen.

## Reproduce the slow runs

Use the same release build with the local-bench feature. The delayed
suite reduces the write and rename batches to ten files. The other
scripts run three repetitions per condition. The
[raw results](https://github.com/ocdi/pilvora/tree/main/benchmarks/results)
include individual timings and operation counts.

    python3 benchmarks/run.py --pilvora --delay-ms 250 > delay-250.json
    python3 benchmarks/summary.py < delay-250.json
    python3 benchmarks/parallel.py > parallel.json
    python3 benchmarks/summary.py < parallel.json
    python3 benchmarks/browse.py > browse.json
    python3 benchmarks/reconnect.py > reconnect.json
    python3 benchmarks/desktop.py > desktop.json

## Remaining comparisons

[Issue #32](https://github.com/ocdi/pilvora/issues/32) tracks these gaps.
Keep results separate by client version, mount options, network latency and
bandwidth, cache state and desktop settings.

- Compare Pilvora, onedriver and rclone mount on explicitly opted-in disposable
  cloud fixtures. Include abraunegg/onedrive only for equivalent sync jobs.
  Separate metadata, content and Graph counts. Isolate listing prefetch
  from polling ([#30](https://github.com/ocdi/pilvora/issues/30)).
- For reconnect and background uploads, record acknowledgement and time
  until an independent reader confirms the final remote bytes
  ([#8](https://github.com/ocdi/pilvora/issues/8)).
- Test combined thumbnails and indexing in GNOME Files and compare with
  Dolphin and Baloo in private desktop sessions. Compare
  idle, first open and repeat under normal and slow connectivity. Record
  responsiveness and cache churn. Never change global settings or clear a
  real cache. Track desktop reads in [#39](https://github.com/ocdi/pilvora/issues/39)
  and [#11](https://github.com/ocdi/pilvora/issues/11), and unexpected
  bandwidth in [#6](https://github.com/ocdi/pilvora/issues/6).

## Git staging during write-back

Run this on a disk-backed checkout with Git and GNU coreutils installed.
Use the release build above. Temporary repositories, the local backend and
SQLite state all live under the checkout's `target` directory. Check the
reported filesystem before comparing disk flush costs.

    python3 benchmarks/git_stage.py --files 20 --runs 3 > git-stage.json

Each sample starts with a fresh repository of tracked Markdown files and
runs `git status` before copying a second directory into it. The `reuse`
case copies identical content so Git can reuse existing objects. The `new`
case changes every file's contents so Git must write new objects. Both
keep `.git` in the synced tree. Compare these three modes for each case.

- `native` runs directly on the host filesystem.
- `immediate` runs `git add .` immediately after `cp -R` returns.
- `settled` waits for the copy's upload queue to empty before staging.

Compare `add_ms` separately from `copy_ms` and the time before and after
staging. Queue waits include polling at 100 ms intervals. When the journal
looks empty, the runner calls `sync-now` to flush buffered timestamps and
checks `status` again before ending the wait. The activity
counts show which uploads and directory refreshes overlapped staging.
They cannot establish how long Git was blocked. After sync and unmount,
the runner checks the backing repository with `git fsck`, verifies the
staged names and compares both the index contents and copied bytes with
the generated files.

Use `--delay-ms 100` with a `local-bench` build to add latency per backend
operation. Use `--debug` for a development build. Keep build type, disk,
file count, Git version and delay fixed when comparing changes.

Use `--expired-objects` to exercise repeat visits with background refresh.
Before timing, the runner lists the loose Git object directories, unmounts,
and marks those snapshots stale in the disposable cache. In the `reuse`
case, check `during_add.directory_refreshes` for foreground listings while
Git updates existing objects' timestamps. A first visit without cached
names can still require a foreground lookup.
