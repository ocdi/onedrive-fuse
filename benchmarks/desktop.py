"""Measure unsolicited reads in an isolated GNOME session."""

import os
import random
import signal
import subprocess
import tempfile
import time
from contextlib import suppress
from pathlib import Path

from run import allocated, cleanup, content_counts, experiment, mount, photos

SESSION = """
set -eu
miner=org.freedesktop.Tracker3.Miner.Files
gsettings set "$miner" index-recursive-directories "[]"
gsettings set "$miner" index-single-directories "[]"
gsettings set "$miner" initial-sleep 0
if [ "$1" = index ]; then
    gsettings set "$miner" index-recursive-directories "['$2']"
    /usr/libexec/localsearch-3 &
    pid=$!
else
    gsettings set org.gnome.nautilus.preferences show-image-thumbnails "$1"
    gtk4-broadwayd --unixsocket="$HOME/http" :5 &
    display=$!
    sleep .3
    nautilus --new-window "$2" &
    pid=$!
fi
sleep 10
kill -0 "$pid"
kill "$pid"
wait "$pid" || true
if [ "$1" != index ]; then
    kill "$display"
    wait "$display" || true
fi
"""


def visit(tmp, point, mode):
    home = tmp / "desktop"
    home.mkdir(mode=0o700)
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "LANG": "C.UTF-8",
        "XDG_RUNTIME_DIR": str(home),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_DATA_HOME": str(home / "data"),
        "XDG_STATE_HOME": str(home / "state"),
        "GSETTINGS_BACKEND": "keyfile",
        "GIO_USE_VFS": "local",
        "GIO_USE_VOLUME_MONITOR": "unix",
        "GDK_BACKEND": "broadway",
        "BROADWAY_DISPLAY": ":5",
        "GTK_A11Y": "none",
    }
    if mode == "index":
        # LocalSearch excludes the system temporary directory by default.
        env["TMPDIR"] = str(home)
    times = {}

    def thumbnails():
        return len(list((home / "cache/thumbnails").glob("[lnx]*/[a-f0-9]*.png")))

    start = time.perf_counter()
    with subprocess.Popen(
        ["dbus-run-session", "--", "sh", "-c", SESSION, "session", mode, point],
        env=env,
        cwd=home,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        start_new_session=True,
    ) as session:
        try:
            while session.poll() is None:
                elapsed = time.perf_counter() - start
                if elapsed > 35:
                    raise TimeoutError("Private session stalled")
                count = thumbnails()
                if count:
                    times.setdefault("first_ms", round(elapsed * 1000))
                if count == 100:
                    times.setdefault("all_ms", round(elapsed * 1000))
                time.sleep(0.1)
            if session.returncode:
                raise RuntimeError("Private desktop session failed")
        finally:
            # The private session does not receive the terminal's Ctrl-C.
            if session.returncode != 0:
                with suppress(ProcessLookupError):
                    os.killpg(session.pid, signal.SIGKILL)
                session.wait()

    return {**times, "thumbnails": thumbnails(), "desktop_cache_bytes": allocated(home / "cache")}


def sample(binary, mode, delay):
    tmp = Path(tempfile.mkdtemp(dir="/tmp"))
    try:
        (tmp / "source/photos").mkdir(parents=True)
        (tmp / "source/listing").mkdir()
        photos(tmp / "source", random.Random(32))
        with mount(tmp, binary, delay) as (point, _, _), (tmp / "events").open("rb") as log:
            if delay and not content_counts(log).get("requests"):
                raise RuntimeError("Rebuild with local-bench")
            stats = visit(tmp, point if mode == "index" else point / "photos", mode)
            counts = content_counts(log)
            # A skipped directory is not evidence of zero content traffic.
            if delay and not counts.get("requests", {}).get("list"):
                raise RuntimeError("Desktop did not enumerate the fixture")
            return {"mode": mode, "delay_ms": delay, **stats, **counts}
    finally:
        cleanup(tmp)


if __name__ == "__main__":
    experiment(
        sample,
        [(mode, d) for d in (0, 250) for mode in ("never", "local-only", "index")],
        seconds=10,
    )
