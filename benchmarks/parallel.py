"""Probe latency while independent file reads occupy range workers."""

import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from threading import Barrier, Semaphore

from run import check, cleanup, content_counts, experiment, mount


def sample(binary, delay, readers, limit):
    tmp = Path(tempfile.mkdtemp(dir="/tmp"))
    try:
        source = tmp / "source"
        (source / "listing").mkdir(parents=True)
        for i in range(readers + 2):
            (source / str(i)).write_bytes(bytes([i]) * 16384)
        with mount(tmp, binary, delay) as (point, _, _), ExitStack() as stack:
            files = [
                stack.enter_context((point / str(i)).open("rb", buffering=0))
                for i in range(readers + 2)
            ]

            def read(i):
                files[i].seek(0)
                check(files[i].read(16384) == bytes([i]) * 16384)

            read(0)
            with (tmp / "events").open("rb") as log, ThreadPoolExecutor(readers + 3) as pool:
                if not content_counts(log).get("requests"):
                    raise RuntimeError("Rebuild with local-bench")
                start = Barrier(readers + 1, timeout=10)
                slots = Semaphore(limit or readers)

                def load(i):
                    start.wait()
                    with slots:
                        read(i)
                    return time.perf_counter()

                pending = [pool.submit(load, i + 2) for i in range(readers)]
                begin = time.perf_counter()
                start.wait()
                time.sleep(0.05)
                active = content_counts(log)

                def probe(action):
                    before = time.perf_counter()
                    action()
                    return round(1000 * (time.perf_counter() - before), 3)

                probes = {
                    "cached_ms": pool.submit(probe, lambda: read(0)),
                    "cold_ms": pool.submit(probe, lambda: read(1)),
                    "list_ms": pool.submit(
                        probe, lambda: check(list((point / "listing").iterdir()) == [])
                    ),
                }
                times = {k: v.result() for k, v in probes.items()}
                finish = max((task.result() for task in pending), default=begin)
                counts = content_counts(log)
                check(counts["backend_reads"] + active["backend_reads"] == readers + 1)
                return {
                    "delay_ms": delay,
                    "readers": readers,
                    "limit": limit,
                    "batch_ms": round(1000 * (finish - begin), 3),
                    "started_before_probes": sum(
                        active.get("requests", {}).get(k, 0) for k in ("download", "read_range")
                    ),
                    **times,
                }
    finally:
        cleanup(tmp)


if __name__ == "__main__":
    experiment(
        sample,
        [
            (d, n, limit)
            for d in (250, 500)
            for n, limit in [(0, None), (4, None), (8, None), (24, None), (24, 6), (24, 5)]
        ],
    )
