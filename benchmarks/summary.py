"""Print a Markdown comparison from a run.py report."""

import json
import sys
from statistics import median


def summarize(report):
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
