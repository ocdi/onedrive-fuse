#!/bin/sh
# Build the checkout before touching the selected systemd user service.
set -eu
usage() {
    echo 'Usage: ./update.sh [--release] [--profile NAME]'
    echo 'Update an installed mount service. Only a running service is restarted.'
}

release=
profile=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --release) release=--release ;;
        --profile)
            if [ "$#" -lt 2 ] || [ -z "$2" ] || [ -n "$profile" ]; then
                usage >&2
                exit 2
            fi
            profile="--profile=$2"
            shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done

cd "$(dirname "$0")"
exec cargo run --locked ${release:+"$release"} -- ${profile:+"$profile"} service update
