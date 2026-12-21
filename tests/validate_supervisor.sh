#!/usr/bin/env bash
set -euo pipefail

bashio::supervisor.version() { printf '%s\n' "$SUPERVISOR_VERSION"; }
bashio::log.info() { :; }
bashio::log.error() { :; }
exec() { [[ "$1" == /usr/local/bin/astronomy-observer ]]; }

for SUPERVISOR_VERSION in 2026.10.1 2026.9.100 2026.10.2.dev0 null; do
    if (source astronomy_observer/run.sh); then
        printf 'Unexpectedly accepted Supervisor %s\n' "$SUPERVISOR_VERSION" >&2
        exit 1
    fi
done
for SUPERVISOR_VERSION in 2026.10.2 2026.11.0 2027.1.0; do
    (source astronomy_observer/run.sh)
done
