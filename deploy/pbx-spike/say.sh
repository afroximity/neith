#!/bin/sh
# Ring the phone and speak the given text once: say.sh "Merhaba" [--urgent]
# The spike PBX is retired (the HT802 registers to deploy/telephony), so this
# goes through Neith: same voice, policy, quiet hours, budgets and audit.
set -eu
cd "$(dirname "$0")/../.."
[ $# -ge 1 ] || { echo "usage: say.sh <text> [--urgent]" >&2; exit 2; }
URGENT=""
if [ "${2:-}" = "--urgent" ]; then URGENT="--urgent"; fi
exec docker compose exec -T neith machinectl call phone-1 "$1" $URGENT
