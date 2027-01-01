"""Compare demand listing with the background refresh queue enabled."""

import tempfile
import time
from pathlib import Path

from run import NAMES, check, cleanup, content_counts, experiment, mount


def sample(binary, delay, refresh):
    tmp = Path(tempfile.mkdtemp(dir="/tmp"))
    try:
        for folder in ["listing", "other", "third"]:
            path = tmp / "source" / folder
            path.mkdir(parents=True)
            for name in NAMES:
                (path / name).touch()
        with (
            mount(tmp, binary, delay, refresh=refresh) as (point, _, ready),
            (tmp / "events").open("rb") as log,
        ):
            time.sleep(2.5)
            before = content_counts(log)
            check("requests" in before)
            elapsed = []
            for folder in ["listing", "other", "third"]:
                start = time.perf_counter()
                check(sorted(p.name for p in (point / folder).iterdir()) == NAMES)
                elapsed.append(round(1000 * (time.perf_counter() - start), 3))
            return {
                "delay_ms": delay,
                "refresh": refresh,
                "ready_ms": round(ready, 3),
                "before": before,
                "list_ms": elapsed,
                "during": content_counts(log),
            }
    finally:
        cleanup(tmp)


if __name__ == "__main__":
    experiment(sample, [(d, refresh) for d in (250, 500) for refresh in (False, True)])
