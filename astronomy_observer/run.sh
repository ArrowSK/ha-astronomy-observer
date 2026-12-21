#!/usr/bin/with-contenv bashio
set -euo pipefail

# Supervisor versions before this release only validated the Ingress session.
supervisor_version="$(bashio::supervisor.version)" || exit 1
if [[ ! "${supervisor_version}" =~ ^([0-9]{4})\.([0-9]{1,2})\.([0-9]{1,3})$ ]] ||
    (( (10#${BASH_REMATCH[1]} * 100 + 10#${BASH_REMATCH[2]}) * 1000 + 10#${BASH_REMATCH[3]} < 202610002 )); then
    bashio::log.error "Astronomy Observer requires stable Supervisor 2026.10.2 or newer for admin-only Ingress"
    exit 1
fi

bashio::log.info "Starting Astronomy Observer"
exec /usr/local/bin/astronomy-observer --options /data/options.json --data-dir /data --config-dir /config
