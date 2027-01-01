"""Linux filesystem baseline. Never accepts an existing mount or profile."""

import argparse
import hashlib
import json
import os
import platform
import random
import re
import resource
import shutil
import subprocess
import tempfile
import time
from collections import Counter
from contextlib import contextmanager
from datetime import date
from pathlib import Path

import PIL
from PIL import Image

MIB = 1024**2
OPTIONS = ["--write", "--ttl", "60", "--delta-interval", "0", "--no-trash"]
NAMES = [f"{i:04}.bin" for i in range(1000)]


def photos(root, rng):
    for i in range(100):
        image = Image.frombytes("RGB", (640, 480), rng.randbytes(640 * 480 * 3))
        image.save(root / "photos" / f"{i}.jpg", quality=85)


def fixtures(root):
    root.mkdir()
    for folder in ("listing", "photos", "writes"):
        (root / folder).mkdir()
    for name in NAMES:
        (root / "listing" / name).write_bytes(name.encode())
    rng = random.Random(32)
    photos(root, rng)
    block = rng.randbytes(MIB)
    for name, count in [("large.bin", 1024), ("stream.bin", 64)]:
        with (root / name).open("wb") as f:
            for _ in range(count):
                f.write(block)
    subprocess.run(
        [
            "ffmpeg",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=24",
            "-t",
            "30",
            "-c:v",
            "mpeg4",
            "-q:v",
            "3",
            "-threads",
            "1",
            "-fflags",
            "+bitexact",
            "-flags:v",
            "+bitexact",
            str(root / "video.mp4"),
        ],
        check=True,
    )
    video = (root / "video.mp4").read_bytes()
    offsets = rng.sample(range(0, len(video) - 65536, 4096), 32)
    return block, video, offsets


def allocated(root):
    total = 0
    for path in root.rglob("*"):
        try:
            total += path.stat().st_blocks * 512
        except FileNotFoundError:  # A temporary cache file was replaced.
            continue
    return total


def content_counts(log):
    events = log.read()
    # A concurrent append may have written the event but not its newline.
    end = events.rfind(b"\n") + 1
    if end < len(events):
        log.seek(end - len(events), os.SEEK_CUR)
        events = events[:end]
    requests = re.findall(rb" local-request (\w+) delay_ms=\d+\n", events)
    reads = re.findall(rb" local-content bytes=(\d+)\n", events)
    counts = {"backend_bytes": sum(map(int, reads)), "backend_reads": len(reads)}
    if requests:
        counts["requests"] = dict(Counter(r.decode() for r in requests))
    return counts


def client_stats(pid):
    status = Path(f"/proc/{pid}/status").read_text()
    peak = int(re.search(r"VmHWM:\s+(\d+)", status)[1])
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK"), peak


def is_mounted(point):
    # stat can fail for a disconnected FUSE mount. Our generated /tmp paths
    # contain no characters that need unescaping in mountinfo.
    return any(
        line.split()[4] == str(point)
        for line in Path("/proc/self/mountinfo").read_text().splitlines()
    )


def cleanup(tmp):
    # rmdir fails on a mount, even if the daemon died during startup.
    try:
        (tmp / "mnt").rmdir()
    except FileNotFoundError:
        pass
    shutil.rmtree(tmp)


@contextmanager
def mount(tmp, binary, delay_ms=0, *, offline=False, refresh=False, write_back=False):
    point = tmp / "mnt"
    point.mkdir()
    env = {"PATH": os.environ["PATH"], "HOME": str(tmp), "LANG": "C"}
    env["PILVORA_BENCH_DELAY_MS"] = str(delay_ms)
    options = (
        ["--offline", "--write", "--write-back"]
        if offline
        else ["--local", tmp / "source", *OPTIONS]
    )
    if write_back and not offline:
        options.append("--write-back")
    if refresh:
        options[options.index("--delta-interval") + 1] = "60"
        options.append("--polling-only")
    start = time.perf_counter()
    with subprocess.Popen(
        [
            binary,
            "--state",
            tmp / "state",
            "--log-file",
            tmp / "events",
            "mount",
            point,
            *options,
        ],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ) as child:
        try:
            while True:
                if child.poll() is not None or time.perf_counter() - start > 15:
                    raise RuntimeError("Local mount failed. Check FUSE permissions and build.")
                if "listing" in os.listdir(point):
                    break
                time.sleep(0.01)
            yield point, child.pid, (time.perf_counter() - start) * 1000
        finally:
            child.terminate()
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            if is_mounted(point):
                subprocess.run(["fusermount3", "-u", point], check=True)


def check(ok):
    if not ok:
        raise RuntimeError("Fixture verification failed")


def save(path, payload):
    with path.open("wb") as f:
        f.write(payload)
        f.flush()
        os.fsync(f.fileno())


def workloads(root, source, data, measure, batch):
    block, video, offsets = data
    for phase in ("first", "repeat"):
        with measure("list_1000", phase):
            check(sorted(os.listdir(root / "listing")) == NAMES)
    with measure("idle_5s", "idle"):
        time.sleep(5)
    for phase in ("first", "repeat"):
        with measure("preview_100", phase):
            for i in range(100):
                with Image.open(root / "photos" / f"{i}.jpg") as image:
                    image.thumbnail((128, 128))
                    check(image.size == (128, 96))
        with measure("read_16k", phase) as first, (root / "large.bin").open("rb", buffering=0) as f:
            chunk = f.read(16384)
            first()
            check(chunk == block[:16384])
        with measure("seek_32", phase) as first, (root / "video.mp4").open("rb", buffering=0) as f:
            for i, offset in enumerate(offsets):
                f.seek(offset)
                chunk = f.read(65536)
                if i == 0:
                    first()
                check(chunk == video[offset : offset + 65536])
        with (
            measure("stream_64m", phase) as first,
            (root / "stream.bin").open("rb", buffering=0) as f,
        ):
            for i in range(64):
                chunk = f.read(MIB)
                if i == 0:
                    first()
                check(chunk == block)

    out = root / "writes"
    backing = source / "writes"
    names = NAMES[:batch]
    payloads = {name: name.encode().ljust(4096, b".") for name in names}
    with measure(f"write_{batch}", "ack"):
        for name, payload in payloads.items():
            save(out / name, payload)
    with measure(f"write_{batch}", "verify"):
        for name, payload in payloads.items():
            check((backing / name).read_bytes() == payload)
    with measure("save_20", "ack"):
        for i in range(20):
            save(out / "edit", bytes([i]) * 4096)
    with measure("save_20", "verify"):
        check((backing / "edit").read_bytes() == bytes([19]) * 4096)
    with measure(f"rename_{batch}", "ack"):
        for name in names:
            (out / name).rename(out / (name + ".new"))
    with measure(f"rename_{batch}", "verify"):
        check(set(os.listdir(backing)) == {"edit", *(n + ".new" for n in names)})
        for name, payload in payloads.items():
            check((backing / (name + ".new")).read_bytes() == payload)


def trial(tmp, binary, data, delay_ms):
    source = tmp / "source"
    rows = []
    pid = None

    @contextmanager
    def measure(name, phase):
        row = {"workload": name, "phase": phase}
        if pid:
            disk = allocated(tmp / "state")
            cpu, _ = client_stats(pid)
        runner = time.process_time()
        start = time.perf_counter()

        def first():
            row["first_ms"] = round((time.perf_counter() - start) * 1000, 4)

        yield first
        row["elapsed_ms"] = round((time.perf_counter() - start) * 1000, 4)
        row["runner_cpu_ms"] = round((time.process_time() - runner) * 1000, 4)
        if pid:
            end, row["client_peak_kib"] = client_stats(pid)
            row["client_cpu_ms"] = round((end - cpu) * 1000)
            row["state_growth_bytes"] = allocated(tmp / "state") - disk
            row.update(content_counts(log))
        rows.append(row)

    if binary:
        with (
            mount(tmp, binary, delay_ms) as (point, pid, ready),
            (tmp / "events").open("rb") as log,
        ):
            rows.append(
                dict(
                    workload="mount",
                    phase="first",
                    elapsed_ms=round(ready, 4),
                    **content_counts(log),
                )
            )
            workloads(point, source, data, measure, 10 if delay_ms else 1000)
            if delay_ms and not any(row.get("requests") for row in rows):
                raise RuntimeError("Rebuild with delay support")
            if not any(row.get("backend_reads") for row in rows):
                raise RuntimeError("Rebuild with --features local-bench")
    else:
        workloads(source, source, data, measure, 1000)
    return rows


def experiment(sample, cases, **metadata):
    """Run a fixed matrix with an independent fixture per sample."""
    binary = Path(__file__).resolve().parents[1] / "target/release/pilvora"
    repetitions = 3
    report = {
        "date": date.today().isoformat(),
        "version": subprocess.check_output([binary, "--version"], text=True).strip(),
        "repetitions": repetitions,
        **metadata,
        "samples": [sample(binary, *case) for _ in range(repetitions) for case in cases],
    }
    print(json.dumps(report, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pilvora", action="store_true", help="also test target/release/pilvora")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument(
        "--delay-ms",
        type=int,
        default=0,
        help="delay each local backend operation (1–1000 ms), run only Pilvora with smaller write and rename batches",
    )
    args = parser.parse_args()
    if not 0 <= args.delay_ms <= 1000 or (args.delay_ms and not args.pilvora):
        parser.error("delay requires --pilvora and must be between 0 and 1000 ms")
    if args.runs < 1:
        parser.error("need at least one repetition")
    target = Path(__file__).resolve().parents[1] / "target"
    scratch = Path("/tmp")
    if shutil.disk_usage(scratch).free < 2 * 1024**3:
        parser.error("need at least 2 GiB free in /tmp")
    binary = target / "release/pilvora"
    report = {
        "schema": 1,
        "date": date.today().isoformat(),
        "arch": platform.machine(),
        "cpu_count": os.cpu_count(),
        "ram_mib": os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE") // MIB,
        "kernel": platform.release().split("-")[0],
        "python": platform.python_version(),
        "pillow": PIL.__version__,
        "ffmpeg": subprocess.check_output(["ffmpeg", "-version"]).decode().split()[2],
        "filesystem": subprocess.check_output(
            ["stat", "-f", "-c", "%T", scratch], text=True
        ).strip(),
        "network": "none",
        "desktop": "none",
        "cache": "fresh fixture, OS cache retained",
        "repetitions": args.runs,
        "local": [],
    }
    if args.pilvora:
        report.update(
            pilvora=[],
            options=["--local", *OPTIONS],
            version=subprocess.check_output([binary, "--version"], text=True).strip(),
        )
    clients = ["local", "pilvora"] if args.pilvora else ["local"]
    if args.delay_ms:
        clients = ["pilvora"]
        del report["local"]
        report["delay_ms"] = args.delay_ms
    for _ in range(args.runs):
        tmp = Path(tempfile.mkdtemp(dir=scratch))
        try:
            data = fixtures(tmp / "source")
            digest = hashlib.sha256(data[1]).hexdigest()
            check(report.setdefault("video_sha256", digest) == digest)
            for client in clients:
                report[client].append(
                    trial(tmp, binary if client == "pilvora" else None, data, args.delay_ms)
                )
                if client == "local" and args.pilvora:
                    shutil.rmtree(tmp / "source/writes")
                    (tmp / "source/writes").mkdir()
        finally:
            cleanup(tmp)
    report["runner_peak_kib"] = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
