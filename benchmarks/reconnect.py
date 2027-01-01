"""Time an offline save burst and subsequent explicit sync with no account."""

import os
import subprocess
import tempfile
import time
from pathlib import Path

from run import check, cleanup, content_counts, experiment, mount, save


def sample(binary, delay):
    tmp = Path(tempfile.mkdtemp(dir="/tmp"))
    source = tmp / "source"
    remote = source / "listing/edit"
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(tmp),
        "LANG": "C",
        "PILVORA_BENCH_DELAY_MS": str(delay),
    }

    def client(*args):
        subprocess.run(
            [
                binary,
                "--state",
                tmp / "state",
                "--log-file",
                tmp / "events",
                *args,
                "--local",
                source,
            ],
            check=True,
            timeout=30,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    try:
        remote.parent.mkdir(parents=True)
        remote.write_bytes(b"initial")
        client("cache", "pin", "/listing")
        with mount(tmp, binary, offline=True) as (point, _, _):
            edit = point / "listing/edit"
            check(edit.read_bytes() == b"initial")
            start = time.perf_counter()
            for i in range(20):
                save(edit, bytes([i]) * 4096)
            ack = (time.perf_counter() - start) * 1000
            expected = bytes([19]) * 4096
            check(edit.read_bytes() == expected)
        check(remote.read_bytes() == b"initial")
        with (tmp / "events").open("rb") as log:
            log.seek(0, 2)
            start = time.perf_counter()
            client("sync")
            check(remote.read_bytes() == expected)
            elapsed = (time.perf_counter() - start) * 1000
            counts = content_counts(log)
            if delay:
                check(counts.get("requests", {}).get("upload", 0) > 0)
        return {
            "delay_ms": delay,
            "ack_ms": round(ack, 3),
            "sync_verified_ms": round(elapsed, 3),
            **counts,
        }
    finally:
        cleanup(tmp)


if __name__ == "__main__":
    experiment(sample, [(0,), (250,), (500,)])
