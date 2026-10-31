#!/bin/bash
# End-to-end softphone lab for the telephony service (M4). Runs on the host without the
# Harel phone, the HT802 or the internet (after the images are built):
#   1. builds and starts the telephony service (loopback only, no ht802-1) and the baresip
#      softphone lab-1 under a unique Compose project,
#   2. the audio regression tests inside the telephony image,
#   3. answer mode: the call is answered, the recording shows the pre-message silence, then
#      speech whose envelope matches the rendered reference, then the call ends,
#   4. ignore mode: outcome no_answer after ring_timeout_s,
#   5. busy mode: outcome busy,
#   6. hangup mode (callee hangs up mid-message): answered + hangup_during_message,
#   7. softphone stopped: unavailable + endpoint_unregistered.
# Usage: deploy/telephony/lab/run-lab.sh [--keep]   (--keep leaves the stack running)
# Ports default away from a running production/spike PBX (5060/5038) and can be overridden.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
TEL="$(dirname "$HERE")"
KEEP=0
[ "${1:-}" = "--keep" ] && KEEP=1

export LAB_SIP_PORT="${LAB_SIP_PORT:-5160}"
export LAB_AMI_PORT="${LAB_AMI_PORT:-5138}"
export LAB_RTP_START="${LAB_RTP_START:-10200}"
export LAB_RTP_END="${LAB_RTP_END:-10299}"
export LAB_PHONE_SIP_PORT="${LAB_PHONE_SIP_PORT:-5170}"
export LAB_PHONE_CTRL_PORT="${LAB_PHONE_CTRL_PORT:-5175}"
export LAB_PHONE_RTP_PORTS="${LAB_PHONE_RTP_PORTS:-10400-10499}"
export LAB_ANSWER_DELAY_S="${LAB_ANSWER_DELAY_S:-2}"
export LAB_UID="${LAB_UID:-$(id -u)}"
export LAB_GID="${LAB_GID:-$(id -g)}"
export LAB_AMI_SECRET="$(python3 -c 'import secrets; print(secrets.token_hex(24))')"
export LAB_SIP_PASSWORD="$(python3 -c 'import secrets; print(secrets.token_hex(16))')"

PROJECT="neith-tlab-$(date +%s)-$$"
WORK="$(mktemp -d /tmp/neith-tlab.XXXXXX)"  # short: AF_UNIX paths max 107 bytes
export LAB_RUN_DIR="$WORK/run"
export LAB_RECORDINGS_DIR="$WORK/recordings"
mkdir -p "$LAB_RUN_DIR" "$LAB_RECORDINGS_DIR"
chmod 700 "$LAB_RUN_DIR"
SOCK="$LAB_RUN_DIR/telephony.sock"
DAEMON="$TEL/neith-telephony.py"
AUDIOCHECK="$TEL/tests/audiocheck.py"
TEXT="Merhaba Oğuzhan. Ben Neith. Bu bir laboratuvar aramasıdır."
PRE_SILENCE_MS=1200
DC=(docker compose -p "$PROJECT" -f "$HERE/compose.yaml")

log() { printf '[lab] %s\n' "$*"; }
fail() { log "FAIL: $*"; exit 1; }

cleanup() {
  status=$?
  if [ "$KEEP" = 1 ]; then
    log "kept running: project $PROJECT, socket $SOCK"
    return
  fi
  if [ "$status" != 0 ]; then
    "${DC[@]}" logs --no-color --tail 80 >"$WORK/compose.log" 2>&1 || true
    log "logs saved to $WORK/compose.log"
  fi
  "${DC[@]}" down -v --remove-orphans >/dev/null 2>&1 || true
  if [ "$status" = 0 ]; then
    mkdir -p "$HERE/recordings"
    cp "$LAB_RECORDINGS_DIR"/*.wav "$HERE/recordings/" 2>/dev/null || true
    rm -rf "$WORK"
  fi
}
trap cleanup EXIT

port_busy() { # proto port
  ss -H -l -n "-$1" "sport = :$2" 2>/dev/null | grep -q .
}
for p in "$LAB_SIP_PORT" "$LAB_PHONE_SIP_PORT"; do
  port_busy u "$p" && fail "UDP port $p is in use; set LAB_SIP_PORT / LAB_PHONE_SIP_PORT"
done
for p in "$LAB_AMI_PORT" "$LAB_PHONE_CTRL_PORT"; do
  port_busy t "$p" && fail "TCP port $p is in use; set LAB_AMI_PORT / LAB_PHONE_CTRL_PORT"
done

log "project $PROJECT: building images"
"${DC[@]}" build -q

log "audio regression tests inside the telephony image"
docker run --rm --entrypoint python3 -u "$LAB_UID:$LAB_GID" -w /opt/neith-telephony \
  neith-telephony:lab -m unittest discover -s tests -p 'test_audio.py' 2>&1 | tail -3

health_registered() {
  python3 "$DAEMON" health --socket "$SOCK" 2>/dev/null \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.exit(0 if d["ok"] and d["registered"]["lab-1"] else 1)'
}

start_mode() { # mode
  export LAB_MODE="$1"
  "${DC[@]}" up -d telephony >/dev/null 2>&1
  "${DC[@]}" up -d --force-recreate softphone >/dev/null 2>&1
  for _ in $(seq 1 60); do
    if [ -S "$SOCK" ] && "${DC[@]}" logs softphone 2>/dev/null | grep -q '"register_ok"' \
        && health_registered; then
      log "mode $1: lab-1 registered"
      return
    fi
    sleep 1
  done
  fail "mode $1: lab-1 did not register within 60 s"
}

call() { # ring_timeout_s -> prints response JSON
  python3 "$DAEMON" call --socket "$SOCK" --endpoint lab-1 --text "$TEXT" --preset robot-1 \
    --pre-silence-ms "$PRE_SILENCE_MS" --ring-timeout-s "$1" --max-call-s 60
}

field() { python3 -c "import json,sys; print(json.loads(sys.argv[1]).get(sys.argv[2]))" "$1" "$2"; }

# --- answer ---------------------------------------------------------------------------------
start_mode answer
log "rendering the reference with the same pipeline"
"${DC[@]}" exec -T -u "$LAB_UID:$LAB_GID" telephony python3 /opt/neith-telephony/neith-telephony.py \
  render --preset robot-1 --pre-silence-ms "$PRE_SILENCE_MS" --text "$TEXT" \
  --out /run/neith/reference.wav >/dev/null
REF_SHA="$(sha256sum "$LAB_RUN_DIR/reference.wav" | cut -d' ' -f1)"
RESP="$(call 20)"
log "answer: $RESP"
[ "$(field "$RESP" outcome)" = answered ] || fail "answer mode: expected answered"
[ "$(field "$RESP" error)" = None ] || fail "answer mode: unexpected error"
[ "$(field "$RESP" audio_sha256)" = "$REF_SHA" ] || fail "answer mode: call audio differs from reference"
for _ in $(seq 1 20); do
  ls "$LAB_RECORDINGS_DIR"/*.wav >/dev/null 2>&1 && break
  sleep 0.5
done
REC="$(ls -t "$LAB_RECORDINGS_DIR"/*.wav 2>/dev/null | head -1)"
[ -n "$REC" ] || fail "answer mode: no recording"
CHECK="$(python3 "$AUDIOCHECK" compare --reference "$LAB_RUN_DIR/reference.wav" \
  --recording "$REC" --pre-silence-ms "$PRE_SILENCE_MS")" || { log "$CHECK"; fail "answer mode: recording check"; }
log "answer recording: $CHECK"

# --- ignore ---------------------------------------------------------------------------------
start_mode ignore
RESP="$(call 8)"
log "ignore: $RESP"
[ "$(field "$RESP" outcome)" = no_answer ] || fail "ignore mode: expected no_answer"
RING_MS="$(field "$RESP" ring_ms)"
[ "$RING_MS" -ge 7000 ] && [ "$RING_MS" -le 15000 ] || fail "ignore mode: ring_ms $RING_MS not ~8 s"

# --- busy -----------------------------------------------------------------------------------
start_mode busy
RESP="$(call 20)"
log "busy: $RESP"
[ "$(field "$RESP" outcome)" = busy ] || fail "busy mode: expected busy"

# --- hangup mid-message ---------------------------------------------------------------------
start_mode hangup
RESP="$(call 20)"
log "hangup: $RESP"
[ "$(field "$RESP" outcome)" = answered ] || fail "hangup mode: expected answered"
[ "$(field "$RESP" error)" = hangup_during_message ] || fail "hangup mode: expected hangup_during_message"

# --- softphone gone -------------------------------------------------------------------------
"${DC[@]}" stop softphone >/dev/null 2>&1
for _ in $(seq 1 45); do
  health_registered || break
  sleep 1
done
RESP="$(call 20)"
log "unregistered: $RESP"
[ "$(field "$RESP" outcome)" = unavailable ] || fail "unregistered: expected unavailable"
[ "$(field "$RESP" error)" = endpoint_unregistered ] || fail "unregistered: expected endpoint_unregistered"

log "PASS: answer, ignore -> no_answer, busy, hangup_during_message, unregistered -> unavailable"
