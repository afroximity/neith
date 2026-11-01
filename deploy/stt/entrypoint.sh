#!/bin/bash
# Prepares the model cache for NEITH_UID, then runs the neith-stt daemon as NEITH_UID:NEITH_GID
# (the recordings directory is 0700 for that user, and the socket must belong to it).
# Any other command is run as that user too (tests, bench, fetch).
set -euo pipefail

: "${NEITH_UID:?set NEITH_UID}"
: "${NEITH_GID:?set NEITH_GID}"
MODELS="${NEITH_STT_MODELS_DIR:-/models}"

if [ "$(id -u)" = "0" ]; then
  mkdir -p "$MODELS"
  # Only the top level: the cache is created by this user, so a recursive chown is not needed.
  chown "$NEITH_UID:$NEITH_GID" "$MODELS"
  chmod 0700 "$MODELS"
  export HOME=/tmp
  run=(setpriv --reuid "$NEITH_UID" --regid "$NEITH_GID" --clear-groups --)
else
  run=()
fi

if [ "$#" -eq 0 ]; then
  exec "${run[@]}" python3 /opt/neith-stt/neith-stt.py serve
fi
exec "${run[@]}" "$@"
