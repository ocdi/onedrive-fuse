"""Compare immediate Git staging with staging after write-back drains."""

import argparse
import json
import os
import sqlite3
import subprocess
import tempfile
import time
from contextlib import closing, nullcontext
from pathlib import Path

from run import check, cleanup, content_counts, mount


def notes(prefix, count):
    return {f"note-{i:04}.md": f"# {prefix} {i}\n".encode() for i in range(count)}


def activity(log):
    data = log.read()
    return {
        "uploads_started": data.count(b" upload pending\n"),
        "directory_refreshes": data.count(b" directory refreshed entries="),
        "uploads_completed": data.count(b" upload committed\n"),
    }


def prime_objects(tmp, binary):
    # Seed real snapshots, then expire only the disposable repository's
    # loose-object directories while the test mount is stopped.
    with mount(tmp, binary, write_back=True) as (point, _, _):
        for folder in (point / "listing/.git/objects").iterdir():
            if len(folder.name) == 2:
                os.listdir(folder)
    (tmp / "mnt").rmdir()
    with closing(sqlite3.connect(tmp / "state/profiles/default/index.sqlite")) as db, db:
        updated = db.execute(
            "UPDATE directories SET checked=-1 WHERE path LIKE '/listing/.git/objects/__'"
        )
        check(updated.rowcount > 0)


def drain(run, tmp, binary, mode):
    if mode == "native":
        return
    args = (tmp, binary, "--state", tmp / "state")
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        if run(*args, "status").splitlines()[0] == b"0 unsynced file(s)":
            # The mount flushes buffered touches before acknowledging sync-now.
            # Only ask after the regular upload timers have drained.
            run(*args, "sync-now")
            if run(*args, "status").splitlines()[0] == b"0 unsynced file(s)":
                return
        time.sleep(0.1)
    raise RuntimeError("Write-back did not drain")


def sample(base, binary, mode, workload, count, delay, *, expired_objects=False):
    tmp = Path(tempfile.mkdtemp(dir=base))
    source = tmp / "source"
    repo = source / "listing"
    env = {"PATH": os.environ["PATH"], "HOME": str(tmp), "LANG": "C", "GIT_CONFIG_NOSYSTEM": "1"}

    def run(cwd, *args):
        return subprocess.check_output(args, cwd=cwd, env=env, timeout=180)

    try:
        original = notes("Original", count)
        incoming = original if workload == "reuse" else notes("Changed", count)
        for directory, contents in [(repo / "original", original), (source / "incoming", incoming)]:
            directory.mkdir(parents=True)
            for name, data in contents.items():
                (directory / name).write_bytes(data)
        run(repo, "git", "init", "-q", "-b", "main")
        run(repo, "git", "add", ".")
        run(
            repo, "git", "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "commit", "-qm", "Seed",
        )
        if expired_objects and mode != "native":
            prime_objects(tmp, binary)
        session = (
            nullcontext((source, None, None))
            if mode == "native"
            else mount(tmp, binary, delay, write_back=True, refresh=expired_objects)
        )
        with session as (point, _, _):
            work = point / "listing"
            check(not run(work, "git", "status", "--porcelain"))
            drain(run, tmp, binary, mode)
            with (tmp / "events").open("a+b") as log:
                if mode != "native" and delay:
                    log.seek(0)
                    check(content_counts(log).get("requests"))
                start = time.perf_counter()
                run(work, "cp", "-R", "../incoming", "copy")
                copied = time.perf_counter()
                if mode == "settled":
                    drain(run, tmp, binary, mode)
                log.seek(0, os.SEEK_END)
                ready = time.perf_counter()
                run(work, "git", "add", ".")
                staged = time.perf_counter()
                events = activity(log)
            drain(run, tmp, binary, mode)
            finished = time.perf_counter()
        # Read back the persisted index and objects outside the timed mount.
        run(repo, "git", "fsck", "--no-progress")
        changed = run(repo, "git", "diff", "--cached", "--name-only").decode().splitlines()
        check(sorted(changed) == sorted(f"copy/{name}" for name in incoming))
        run(repo, "git", "checkout-index", "--all", f"--prefix={tmp}/verify/")
        for name, data in incoming.items():
            check((repo / "copy" / name).read_bytes() == data)
            check((tmp / "verify/copy" / name).read_bytes() == data)
        return {
            "mode": mode,
            "workload": workload,
            "copy_ms": round(1000 * (copied - start), 3),
            "before_add_ms": round(1000 * (ready - copied), 3),
            "add_ms": round(1000 * (staged - ready), 3),
            "after_add_ms": round(1000 * (finished - staged), 3),
            "during_add": events,
        }
    finally:
        cleanup(tmp)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--files", type=int, default=20)
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--debug", action="store_true")
    parser.add_argument(
        "--expired-objects", action="store_true",
        help="Prime Git object listings and enable background refresh on remount",
    )
    args = parser.parse_args()
    if min(args.files, args.runs) < 1 or not 0 <= args.delay_ms <= 1000:
        parser.error("Use positive file and run counts and 0–1000 ms delay")
    base = Path(__file__).resolve().parents[1] / "target"
    binary = base / ("debug" if args.debug else "release") / "pilvora"
    report = {
        "filesystem": subprocess.check_output(["stat", "-f", "-c", "%T", base], text=True).strip(),
        "git": subprocess.check_output(["git", "--version"], text=True).strip(),
        "version": subprocess.check_output([binary, "--version"], text=True).strip(),
        **vars(args),
        "samples": [
            sample(
                base, binary, mode, workload, args.files, args.delay_ms,
                expired_objects=args.expired_objects,
            )
            for _ in range(args.runs)
            for workload in ("reuse", "new")
            for mode in ("native", "immediate", "settled")
        ],
    }
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
