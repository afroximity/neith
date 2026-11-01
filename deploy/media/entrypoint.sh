#!/bin/bash
# Prepares var/media for NEITH_UID (clips/ and cache/ belong to the service; music/ is the
# owner's and is only created if missing, never chowned recursively), then runs the neith-media
# daemon as NEITH_UID:NEITH_GID so the socket and every clip belong to the owner.
# Any other command is run as that user too (tests, render, clip).
set -euo pipefail

: "${NEITH_UID:?set NEITH_UID}"
: "${NEITH_GID:?set NEITH_GID}"
MEDIA="${NEITH_MEDIA_DIR:-/media}"

if [ "$(id -u)" = "0" ]; then
  mkdir -p "$MEDIA/music" "$MEDIA/clips" "$MEDIA/cache"
  # Top levels only: everything below is created by that user. A fresh bind mount is root's.
  chown "$NEITH_UID:$NEITH_GID" "$MEDIA" "$MEDIA/clips" "$MEDIA/cache"
  if [ "$(stat -c %u "$MEDIA/music")" = "0" ]; then
    chown "$NEITH_UID:$NEITH_GID" "$MEDIA/music"
  fi
  # The socket directory (var/run) normally exists and belongs to the owner; a fresh one
  # created by Docker is root's and gets the same treatment.
  SOCK_DIR="$(dirname "${NEITH_MEDIA_SOCKET:-/run/neith/media.sock}")"
  mkdir -p "$SOCK_DIR"
  if [ "$(stat -c %u "$SOCK_DIR")" = "0" ]; then
    chown "$NEITH_UID:$NEITH_GID" "$SOCK_DIR"
    chmod 0700 "$SOCK_DIR"
  fi
  export HOME=/tmp
  run=(setpriv --reuid "$NEITH_UID" --regid "$NEITH_GID" --clear-groups --)
else
  run=()
fi

if [ "$#" -eq 0 ]; then
  exec "${run[@]}" python3 /opt/neith-media/neith-media.py serve
fi
exec "${run[@]}" "$@"
