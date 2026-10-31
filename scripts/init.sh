#!/bin/sh
set -eu
mkdir -p var/state var/output var/run
# var/run holds the provider gateway socket (ADR 007/008); owner's UID only.
chmod 700 var/state var/output var/run
if [ ! -f .env ]; then
  {
    printf 'NEITH_UID=%s\nNEITH_GID=%s\n' "$(id -u)" "$(id -g)"
    printf '# NEITH_PROVIDER overrides [provider] connector in config/neith.toml\n'
    printf '# (disabled | fake | claude-code); unset uses the config file.\n'
    printf '# NEITH_PROVIDER=claude-code\n'
    printf '# Home coordinates for the weather (Open-Meteo); unset disables it.\n'
    printf '# NEITH_HOME_LAT=\n# NEITH_HOME_LON=\n'
  } > .env
fi
