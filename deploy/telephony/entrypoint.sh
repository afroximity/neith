#!/bin/bash
# Generates the Asterisk configuration from the environment, then runs Asterisk and the
# neith-telephony daemon side by side. If either exits, the container exits.
set -euo pipefail

: "${NEITH_AMI_SECRET:?set NEITH_AMI_SECRET (random, e.g. openssl rand -hex 24)}"
LAN_BIND="${NEITH_SIP_LAN_BIND-10.10.10.1:5060}"   # empty disables the device-LAN transport
LO_BIND="${NEITH_SIP_LO_BIND-127.0.0.1:5060}"      # empty disables the loopback transport
AMI_PORT="${NEITH_AMI_PORT:-5038}"
RTP_START="${NEITH_RTP_START:-10000}"
RTP_END="${NEITH_RTP_END:-10100}"
SOCKET="${NEITH_TELEPHONY_SOCKET:-/run/neith/telephony.sock}"
RECORDINGS="${NEITH_RECORDINGS_DIR-/recordings}"     # empty disables inbound recording
SPOOL=/var/spool/neith-in
IN_MAX_S="${NEITH_INBOUND_MAX_S:-180}"
IN_ATMO="${NEITH_INBOUND_ATMOSPHERE:-line}"
TTS_ENGINE="${NEITH_TTS_ENGINE:-piper}"
MEDIA="${NEITH_MEDIA_DIR-/media}"                    # read-only; audio segments (ADR 019)
[ -n "$MEDIA" ] && [ ! -d "$MEDIA" ] && MEDIA=""
case "$IN_MAX_S" in ''|*[!0-9]*) echo "NEITH_INBOUND_MAX_S must be a number of seconds" >&2; exit 2;; esac
[ "$IN_MAX_S" -ge 5 ] && [ "$IN_MAX_S" -le 3600 ] || { echo "NEITH_INBOUND_MAX_S out of range (5..3600)" >&2; exit 2; }

host_of() { echo "${1%:*}"; }
case "$LAN_BIND$LO_BIND" in *0.0.0.0*) echo "refusing to bind SIP to 0.0.0.0" >&2; exit 2;; esac

cp /opt/neith-asterisk/*.conf /etc/asterisk/
sed -i 's|^astdbdir => .*|astdbdir => /var/lib/neith-astdb|' /etc/asterisk/asterisk.conf

endpoint() { # name transport media_address password
  cat <<EOF

[$1]
type=endpoint
transport=$2
context=neith-in
disallow=all
allow=ulaw
allow=alaw
direct_media=no
rtp_symmetric=yes
media_address=$3
bind_rtp_to_media_address=yes
auth=$1
aors=$1
callerid=NEITH <100>

[$1]
type=auth
auth_type=userpass
username=$1
password=$4

[$1]
type=aor
max_contacts=1
remove_existing=yes
qualify_frequency=30
EOF
}

ENDPOINTS=""
{
  printf '[global]\ntype=global\nuser_agent=Neith\n'
  if [ -n "$LAN_BIND" ]; then
    printf '\n[transport-lan]\ntype=transport\nprotocol=udp\nbind=%s\n' "$LAN_BIND"
    if [ -n "${NEITH_SIP_PASSWORD:-}" ]; then
      endpoint ht802-1 transport-lan "$(host_of "$LAN_BIND")" "$NEITH_SIP_PASSWORD"
    fi
  fi
  if [ -n "$LO_BIND" ]; then
    printf '\n[transport-lo]\ntype=transport\nprotocol=udp\nbind=%s\n' "$LO_BIND"
    if [ -n "${NEITH_LAB_SIP_PASSWORD:-}" ]; then
      endpoint lab-1 transport-lo "$(host_of "$LO_BIND")" "$NEITH_LAB_SIP_PASSWORD"
    fi
  fi
} > /etc/asterisk/pjsip.conf
[ -n "$LAN_BIND" ] && [ -n "${NEITH_SIP_PASSWORD:-}" ] && ENDPOINTS="ht802-1"
[ -n "$LO_BIND" ] && [ -n "${NEITH_LAB_SIP_PASSWORD:-}" ] && ENDPOINTS="${ENDPOINTS:+$ENDPOINTS,}lab-1"
[ -n "$ENDPOINTS" ] || { echo "no endpoint configured (NEITH_SIP_PASSWORD / NEITH_LAB_SIP_PASSWORD)" >&2; exit 2; }

cat > /etc/asterisk/manager.conf <<EOF
[general]
enabled=yes
port=$AMI_PORT
bindaddr=127.0.0.1
displayconnects=no
allowmultiplelogin=yes

[neith]
secret=$NEITH_AMI_SECRET
deny=0.0.0.0/0.0.0.0
permit=127.0.0.1/255.255.255.255
read=system,call,user,reporting,dtmf
write=system,call,originate,reporting
writetimeout=5000
EOF

printf '[general]\nrtpstart=%s\nrtpend=%s\n' "$RTP_START" "$RTP_END" > /etc/asterisk/rtp.conf
# The dialplan's backstop limit is 15 s above the daemon's, which ends the call itself.
mkdir -p "$SPOOL" && chmod 700 "$SPOOL"
printf 'NEITH_IN_SPOOL=%s\nNEITH_IN_MAX_S=%s\n' "$SPOOL" "$((IN_MAX_S + 15))" \
  > /etc/asterisk/neith-globals.conf
chmod 600 /etc/asterisk/pjsip.conf /etc/asterisk/manager.conf

asterisk -f &
AST_PID=$!
python3 /opt/neith-telephony/neith-telephony.py serve \
  --socket "$SOCKET" --ami-port "$AMI_PORT" --endpoints "$ENDPOINTS" \
  --sounds-dir /usr/share/asterisk/sounds/neith \
  ${RECORDINGS:+--recordings-dir "$RECORDINGS"} --spool-dir "$SPOOL" \
  ${MEDIA:+--media-dir "$MEDIA"} \
  --inbound-max-s "$IN_MAX_S" --inbound-atmosphere "$IN_ATMO" --tts-engine "$TTS_ENGINE" \
  ${NEITH_UID:+--socket-uid "$NEITH_UID"} ${NEITH_GID:+--socket-gid "$NEITH_GID"} &
DAEMON_PID=$!

trap 'kill -TERM $DAEMON_PID $AST_PID 2>/dev/null || true' TERM INT
set +e
wait -n $AST_PID $DAEMON_PID
STATUS=$?
kill -TERM $DAEMON_PID $AST_PID 2>/dev/null
wait
exit $STATUS
