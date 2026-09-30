#!/bin/sh
set -eu
mkdir -p var/state var/output
chmod 700 var/state var/output
if [ ! -f .env ]; then
  printf 'NEITH_UID=%s\nNEITH_GID=%s\nNEITH_PROVIDER=disabled\n' "$(id -u)" "$(id -g)" > .env
fi
