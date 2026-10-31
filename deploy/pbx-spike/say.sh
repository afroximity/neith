#!/bin/sh
# Ring the Harel phone and speak the given Turkish text once: say.sh "Merhaba"
set -eu
cd "$(dirname "$0")/../.."
[ $# -ge 1 ] || { echo "usage: say.sh <text>" >&2; exit 2; }
TEXT="$*"
docker compose --env-file .env -f deploy/pbx-spike/compose.yaml exec -T -e TEXT="$TEXT" pbx sh -c '
set -eu
NAME=neith-say-$(date +%s)
espeak-ng -v tr -s 140 -p 30 -a 180 -w /tmp/say.wav "$TEXT"
sox /tmp/say.wav -r 8000 -c 1 -b 16 /usr/share/asterisk/sounds/$NAME.wav sinc 300-3400 gain -n -3
printf "Channel: PJSIP/ht802-1\nCallerID: NEITH <100>\nMaxRetries: 0\nWaitTime: 30\nContext: neith\nExtension: say\nPriority: 1\nSet: NEITH_FILE=%s\n" "$NAME" > /tmp/neith.call
mv /tmp/neith.call /var/spool/asterisk/outgoing/neith.call
echo "queued $NAME"'
