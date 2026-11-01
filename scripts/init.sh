#!/bin/sh
set -eu
mkdir -p var/state var/output var/run var/recordings
# var/run holds the provider gateway, telephony and speech-to-text sockets
# (ADR 007/008/010/014); var/recordings the owner's phone recordings (ADR 014).
# Owner's UID only.
chmod 700 var/state var/output var/run var/recordings
if [ ! -f .env ]; then
  {
    printf 'NEITH_UID=%s\nNEITH_GID=%s\n' "$(id -u)" "$(id -g)"
    printf '# NEITH_PROVIDER overrides [provider] connector in config/neith.toml\n'
    printf '# (disabled | fake | claude-code | openai-compatible); unset uses the config file.\n'
    printf '# NEITH_PROVIDER=claude-code\n'
    printf '# Home coordinates for the weather (Open-Meteo); unset disables it.\n'
    printf '# NEITH_HOME_LAT=\n# NEITH_HOME_LON=\n'
  } > .env
  chmod 600 .env
fi
# Telephony service (deploy/telephony, ADR 009): a random Asterisk manager
# secret and a softphone (lab-1) SIP password, added once and never printed.
# NEITH_SIP_PASSWORD (the HT802 account) is set by the owner to match the device.
secret() { od -An -tx1 -N24 /dev/urandom | tr -d ' \n'; }
if ! grep -q '^NEITH_AMI_SECRET=' .env; then
  printf 'NEITH_AMI_SECRET=%s\n' "$(secret)" >> .env
fi
if ! grep -q '^NEITH_LAB_SIP_PASSWORD=' .env; then
  printf 'NEITH_LAB_SIP_PASSWORD=%s\n' "$(secret)" >> .env
fi
if ! grep -q 'NEITH_SIP_PASSWORD=' .env; then
  printf '# NEITH_SIP_PASSWORD= (HT802 FXS1 / endpoint ht802-1; must match the device)\n' >> .env
fi
