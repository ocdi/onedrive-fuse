#!/usr/bin/env bash
# Run from the repository root with OSV-Scanner and jq on PATH.
# An optional base checkout limits failures to newly affected packages.
set -euo pipefail

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

scan() {
    local root=$1 output=$2 status=0
    shift 2
    (
        cd "$root" || exit 2
        osv-scanner scan source --offline "$@" --all-packages --format json \
            -L Cargo.lock -L gui/Cargo.lock -L website/requirements.txt
    ) > "$tmp/report.json" || status=$?
    # OSV exits 1 for findings. Propagate operational failures.
    if (( status > 1 )); then
        exit "$status"
    fi
    jq -r --arg prefix "$(realpath "$root")/" '
        if (.results | length) != 3 then error("Expected three dependency files") end |
        .results[] | (.source.path | ltrimstr($prefix)) as $file |
        .packages[] | .package as $pkg | .vulnerabilities[]? |
        [$file, $pkg.purl, ("https://osv.dev/" + .id)] | @tsv
    ' "$tmp/report.json" | LC_ALL=C sort -u > "$output"
}

# Compare both revisions against the same locally downloaded databases.
scan . "$tmp/current" --download-offline-databases
if [[ -n ${1:-} ]]; then
    scan "$1" "$tmp/base"
    LC_ALL=C comm -13 "$tmp/base" "$tmp/current" > "$tmp/findings"
else
    cp "$tmp/current" "$tmp/findings"
fi

if [[ -s $tmp/findings ]]; then
    cat "$tmp/findings"
    exit 1
fi
