#!/bin/sh
# Ring the phone now and speak the given text verbatim:
#   say.sh "Merhaba" [--urgent] [--wait <seconds>]
# The spike PBX is retired (the HT802 registers to deploy/telephony), so this
# goes through Neith's owner call: no model, no dice, no delay; quiet hours
# need --urgent; budgets and audit apply. --wait prints the call outcome.
set -eu
cd "$(dirname "$0")/../.."
[ $# -ge 1 ] || { echo "usage: say.sh <text> [--urgent] [--wait <seconds>]" >&2; exit 2; }
TEXT="$1"; shift
exec docker compose exec -T neith machinectl call phone-1 "$TEXT" "$@"
