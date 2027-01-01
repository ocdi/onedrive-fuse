"""Print a Markdown comparison from a run.py or parallel.py report."""

import json
import sys
from statistics import median


def parallel_table(report):
    groups = {}
    for row in report["samples"]:
        key = row["delay_ms"], row["readers"], row["limit"]
        groups.setdefault(key, []).append(row)

    yield "| Delay ms | Bulk reads | Bulk limit | Cached ms | Cold ms (range) | List ms | Batch ms |"
    yield "| ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
    for (delay, readers, limit), rows in groups.items():
        if len(rows) != report["repetitions"]:
            raise ValueError("Incomplete repetitions")
        cold = [r["cold_ms"] for r in rows]
        cached = median(r["cached_ms"] for r in rows)
        listing = median(r["list_ms"] for r in rows)
        batch = f"{median(r['batch_ms'] for r in rows):.0f}" if readers else "—"
        yield (
            f"| {delay} | {readers} | {limit or '—'} | {cached:.2f} | "
            f"{median(cold):.0f} ({min(cold):.0f}–{max(cold):.0f}) | {listing:.0f} | {batch} |"
        )


def summarize(report):
    if "samples" in report:
        yield from parallel_table(report)
        return
    groups = {}
    for client in ("local", "pilvora"):
        for run in report.get(client, []):
            for row in run:
                key = row["workload"], row["phase"]
                groups.setdefault(key, {}).setdefault(client, []).append(row)

    def times(rows):
        if not rows:
            return "—"
        values = [row["elapsed_ms"] for row in rows]
        if len(values) != report["repetitions"]:
            raise ValueError("Incomplete repetitions")
        return f"{median(values):,.3f} ({min(values):,.3f}–{max(values):,.3f})"

    yield "| Workload | Phase | Local ms | Pilvora ms | Pilvora backend bytes |"
    yield "| --- | --- | ---: | ---: | ---: |"
    for (name, phase), clients in groups.items():
        local = times(clients.get("local"))
        mount = times(clients.get("pilvora"))
        sizes = [r["backend_bytes"] for r in clients.get("pilvora", [])]
        content = f"{median(sizes):,.0f}" if sizes else "—"
        yield f"| {name} | {phase} | {local} | {mount} | {content} |"


if __name__ == "__main__":
    for line in summarize(json.load(sys.stdin)):
        print(line)
