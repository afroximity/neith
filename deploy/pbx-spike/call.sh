#!/bin/sh
# Ring the HT802 FXS1 phone through the spike PBX and play the greeting on answer.
set -eu
cd "$(dirname "$0")/../.."
docker compose --env-file .env -f deploy/pbx-spike/compose.yaml exec -T pbx sh -c '
printf "Channel: PJSIP/ht802-1\nCallerID: NEITH <100>\nMaxRetries: 0\nWaitTime: 30\nContext: neith\nExtension: hello\nPriority: 1\n" > /tmp/neith.call
mv /tmp/neith.call /var/spool/asterisk/outgoing/neith.call
echo queued'
