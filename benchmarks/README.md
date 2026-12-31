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

## Remaining comparisons

[Issue #32](https://github.com/ocdi/pilvora/issues/32) tracks these gaps.
Keep results separate by client version, mount options, network latency and
bandwidth, cache state and desktop settings.

- Compare Pilvora, onedriver and rclone mount on explicitly opted-in disposable
  cloud fixtures. Include abraunegg/onedrive only for equivalent sync jobs.
  Separate metadata, content and Graph counts. Test listing prefetch on and
  off independently ([#30](https://github.com/ocdi/pilvora/issues/30)).
- For reconnect and background uploads, record acknowledgement and time
  until an independent reader confirms the final remote bytes
  ([#8](https://github.com/ocdi/pilvora/issues/8)).
- In private desktop sessions, vary thumbnails and indexing independently
  in GNOME Files with Tracker/LocalSearch and Dolphin with Baloo. Compare
  idle, first open and repeat under normal and slow connectivity. Record
  responsiveness and cache churn. Never change global settings or clear a
  real cache. Track desktop reads in [#39](https://github.com/ocdi/pilvora/issues/39)
  and [#11](https://github.com/ocdi/pilvora/issues/11), and unexpected
  bandwidth in [#6](https://github.com/ocdi/pilvora/issues/6).
