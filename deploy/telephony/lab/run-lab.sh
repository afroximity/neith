#!/bin/bash
# End-to-end softphone lab for the telephony service (M4). Runs on the host without the
# Harel phone, the HT802 or the internet (after the images are built):
#   1. builds and starts the telephony service (loopback only, no ht802-1) and the baresip
#      softphone lab-1 under a unique Compose project,
#   2. the audio regression tests inside the telephony image,
#   3. answer mode (atmosphere `line`): the call is answered, the recording shows the
#      pre-message line hiss (no speech), then speech whose envelope matches the rendered
#      reference, then the call ends,
#   4. ignore mode: outcome no_answer after ring_timeout_s,
#   5. busy mode: outcome busy,
#   6. hangup mode (callee hangs up mid-message): answered + hangup_during_message,
#   7. inbound (ADR 011): lab-1 dials 700, plays the fixture WAV as its microphone, presses 9
#      and hangs up -> the inbox has one recording with keys "9", hangup_by caller, audio
#      correlating with the fixture; ack empties the inbox, also after a service restart,
#   8. inbound with `0#`: Neith ends the call on `#` -> keys "0#",
#   9. segmented calls (ADR 019): tts, a clip from the read-only media mount, the question,
#      a collect window, tts. lab-1 presses 1 after the question -> collected "1" and the
#      window cut short; no press -> collected "" after the timeout; hang-up during the clip
#      -> answered + hangup_during_message, collected "",
#  10. softphone stopped: unavailable + endpoint_unregistered.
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
export LAB_STORE_DIR="$WORK/store"
export LAB_MEDIA_DIR="$WORK/media"
export LAB_INBOUND_MAX_S="${LAB_INBOUND_MAX_S:-30}"
mkdir -p "$LAB_RUN_DIR" "$LAB_RECORDINGS_DIR" "$LAB_STORE_DIR" "$LAB_MEDIA_DIR/clips"
# A 3 s "song" for the clip segment: a little melody, 8 kHz mono 16-bit like the media service.
python3 - "$LAB_MEDIA_DIR/clips/lab-clip.wav" <<'PY'
import math, struct, sys, wave
notes = [392, 440, 494, 523, 494, 440]
frames = bytearray()
for i in range(8000 * 3):
    hz = notes[(i // 4000) % len(notes)]
    env = min(1.0, (i % 4000) / 200, (4000 - i % 4000) / 200)
    frames += struct.pack("<h", int(9000 * env * math.sin(2 * math.pi * hz * i / 8000)))
with wave.open(sys.argv[1], "wb") as w:
    w.setnchannels(1); w.setsampwidth(2); w.setframerate(8000); w.writeframes(bytes(frames))
PY
chmod 700 "$LAB_RUN_DIR" "$LAB_STORE_DIR"
FIXTURE="$TEL/tests/fixtures/merhaba-robot-1.wav"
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

log "audio, atmosphere and segment tests inside the telephony image (real sox)"
docker run --rm --entrypoint python3 -u "$LAB_UID:$LAB_GID" -w /opt/neith-telephony \
  neith-telephony:lab -m unittest discover -s tests -p 'test_[as]*.py' 2>&1 | tail -3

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

inbox() { python3 "$DAEMON" inbox --socket "$SOCK" 2>/dev/null; }
inbox_count() { inbox | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["items"]))' 2>/dev/null || echo -1; }
first_item() { inbox | python3 -c 'import json,sys; print(json.dumps(json.load(sys.stdin)["items"][0]))'; }

wait_inbox() { # count timeout_s
  for _ in $(seq 1 $(( $2 * 2 ))); do
    [ "$(inbox_count)" = "$1" ] && return 0
    sleep 0.5
  done
  return 1
}

# --- answer ---------------------------------------------------------------------------------
start_mode answer
log "rendering the reference with the same pipeline"
"${DC[@]}" exec -T -u "$LAB_UID:$LAB_GID" telephony python3 /opt/neith-telephony/neith-telephony.py \
  render --preset robot-1 --pre-silence-ms "$PRE_SILENCE_MS" --text "$TEXT" \
  --out /run/neith/reference.wav >/dev/null
REF_SHA="$(sha256sum "$LAB_RUN_DIR/reference.wav" | cut -d' ' -f1)"
CALL_ID="lab-answer-$$"
"${DC[@]}" exec -T -u "$LAB_UID:$LAB_GID" telephony python3 /opt/neith-telephony/neith-telephony.py \
  render --preset robot-1 --pre-silence-ms "$PRE_SILENCE_MS" --text "$TEXT" \
  --atmosphere line --seed "$CALL_ID" --out /run/neith/reference-line.wav >/dev/null
REF_LINE_SHA="$(sha256sum "$LAB_RUN_DIR/reference-line.wav" | cut -d' ' -f1)"
[ "$REF_SHA" != "$REF_LINE_SHA" ] || fail "atmosphere line renders like none"
RESP="$(python3 "$DAEMON" call --socket "$SOCK" --endpoint lab-1 --text "$TEXT" --preset robot-1 \
  --pre-silence-ms "$PRE_SILENCE_MS" --ring-timeout-s 20 --max-call-s 60 --atmosphere line \
  --id "$CALL_ID")"
log "answer: $RESP"
REF_SHA="$REF_LINE_SHA"
[ "$(field "$RESP" outcome)" = answered ] || fail "answer mode: expected answered"
[ "$(field "$RESP" error)" = None ] || fail "answer mode: unexpected error"
[ "$(field "$RESP" audio_sha256)" = "$REF_SHA" ] || fail "answer mode: call audio differs from reference"
for _ in $(seq 1 20); do
  ls "$LAB_RECORDINGS_DIR"/*.wav >/dev/null 2>&1 && break
  sleep 0.5
done
REC="$(ls -t "$LAB_RECORDINGS_DIR"/*.wav 2>/dev/null | head -1)"
[ -n "$REC" ] || fail "answer mode: no recording"
CHECK="$(python3 "$AUDIOCHECK" compare --reference "$LAB_RUN_DIR/reference-line.wav" \
  --recording "$REC" --pre-silence-ms "$PRE_SILENCE_MS" --skip-head-ms 100)" || { log "$CHECK"; fail "answer mode: recording check"; }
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

# --- inbound: the owner calls 700, speaks, presses 9, hangs up --------------------------------
[ "$(inbox_count)" = 0 ] || fail "inbound: inbox not empty before the test"
export LAB_DTMF=9 LAB_HANGUP_AFTER_S=6.5
start_mode dial
wait_inbox 1 40 || fail "inbound: no recording in the inbox"
ITEM="$(first_item)"
log "inbound: $ITEM"
[ "$(field "$ITEM" keys)" = 9 ] || fail "inbound: expected keys 9"
[ "$(field "$ITEM" hangup_by)" = caller ] || fail "inbound: expected hangup_by caller"
[ "$(field "$ITEM" empty)" = False ] || fail "inbound: recording flagged empty"
[ "$(field "$ITEM" endpoint)" = lab-1 ] || fail "inbound: expected endpoint lab-1"
REC_ID="$(field "$ITEM" id)"
MONTH="$(field "$ITEM" started_at | cut -c1-7)"
STORED="$LAB_STORE_DIR/$MONTH/$REC_ID.wav"
[ -f "$STORED" ] || fail "inbound: $STORED missing"
[ "$(sha256sum "$STORED" | cut -d' ' -f1)" = "$(field "$ITEM" audio_sha256)" ] \
  || fail "inbound: audio_sha256 mismatch"
[ "$(stat -c %a "$LAB_STORE_DIR/$MONTH")" = 700 ] || fail "inbound: month folder not 0700"
CHECK="$(python3 "$AUDIOCHECK" correlate --reference "$FIXTURE" --recording "$STORED")" \
  || { log "$CHECK"; fail "inbound: recording does not match the fixture"; }
log "inbound recording: $CHECK"
ACK="$(python3 "$DAEMON" ack --socket "$SOCK" --id "$REC_ID")"
[ "$(field "$ACK" ok)" = True ] || fail "inbound: ack failed: $ACK"
[ "$(inbox_count)" = 0 ] || fail "inbound: inbox not empty after ack"
"${DC[@]}" restart telephony >/dev/null 2>&1
for _ in $(seq 1 60); do [ "$(inbox_count)" != -1 ] && break; sleep 0.5; done
[ "$(inbox_count)" = 0 ] || fail "inbound: ack not persisted across a restart"
log "inbound: ack persisted across a restart"
if "${DC[@]}" logs telephony 2>/dev/null | grep -q "Merhaba"; then fail "inbound: text in logs"; fi

# --- inbound with 0#: Neith ends the call on # ------------------------------------------------
export LAB_DTMF="0#" LAB_HANGUP_AFTER_S=20
start_mode dial
wait_inbox 1 40 || fail "inbound #: no recording in the inbox"
ITEM="$(first_item)"
log "inbound #: $ITEM"
[ "$(field "$ITEM" keys)" = "0#" ] || fail "inbound #: expected keys 0#"
[ "$(field "$ITEM" hangup_by)" = caller ] || fail "inbound #: expected hangup_by caller"
[ "$(field "$ITEM" duration_ms)" -lt 10000 ] || fail "inbound #: call not ended by #"
"${DC[@]}" logs softphone 2>/dev/null | grep -q '"closed"' || fail "inbound #: call not closed"
python3 "$DAEMON" ack --socket "$SOCK" --id "$(field "$ITEM" id)" >/dev/null
export LAB_DTMF="" LAB_HANGUP_AFTER_S=1.5

# --- segmented calls (ADR 019) --------------------------------------------------------------
SEGMENTS='[{"tts":"Merhaba. Sana bir şey çalacağım."},{"audio":"clips/lab-clip.wav"},{"tts":"Beğendin mi? Evet için 1, hayır için 2."},{"collect":{"max_digits":1,"timeout_s":8,"valid":"12"}},{"tts":"Tamam."}]'
seg_call() { # id -> prints response JSON
  python3 "$DAEMON" call --socket "$SOCK" --endpoint lab-1 --segments "$SEGMENTS" \
    --preset robot-1 --pre-silence-ms "$PRE_SILENCE_MS" --ring-timeout-s 20 --max-call-s 60 \
    --atmosphere line --id "$1"
}
seg() { # json index key
  python3 -c "import json,sys; print(json.loads(sys.argv[1])['segments'][int(sys.argv[2])][sys.argv[3]])" "$1" "$2" "$3"
}
SEG_ID="lab-seg-$$"
INFO="$("${DC[@]}" exec -T -u "$LAB_UID:$LAB_GID" telephony python3 /opt/neith-telephony/neith-telephony.py \
  render --preset robot-1 --pre-silence-ms "$PRE_SILENCE_MS" --atmosphere line --seed "$SEG_ID" \
  --segments "$SEGMENTS" --media-dir /media --out /run/neith/seg-ref.wav)"
# The collect window opens after the pre-silence, the greeting, the clip and the question.
COLLECT_AT_MS="$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(int(sys.argv[2]) + sum(s["audio_ms"] for s in d["segments"][:3]))' "$INFO" "$PRE_SILENCE_MS")"
CLIP_AT_MS="$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(int(sys.argv[2]) + d["segments"][0]["audio_ms"])' "$INFO" "$PRE_SILENCE_MS")"
PRESS_MS=$((COLLECT_AT_MS + 2000))
log "segments: rendered $INFO; pressing 1 at ${PRESS_MS} ms (window opens at ${COLLECT_AT_MS} ms)"

export LAB_DTMF=1 LAB_DTMF_AT_S="$(python3 -c "print($PRESS_MS / 1000)")"
start_mode answer
RESP="$(seg_call "$SEG_ID")"
log "segments, press 1: $RESP"
[ "$(field "$RESP" outcome)" = answered ] || fail "segments: expected answered"
[ "$(field "$RESP" error)" = None ] || fail "segments: unexpected error"
[ "$(field "$RESP" collected)" = 1 ] || fail "segments: expected collected 1"
[ "$(field "$RESP" audio_sha256)" = "$(sha256sum "$LAB_RUN_DIR/seg-ref.wav" | cut -d' ' -f1)" ] \
  || fail "segments: call audio differs from the rendered reference"
W_START="$(seg "$RESP" 3 start_ms)"; W_END="$(seg "$RESP" 3 end_ms)"
[ "$W_START" -le $((PRESS_MS + 300)) ] && [ "$PRESS_MS" -le $((W_START + 8000)) ] \
  || fail "segments: the press at $PRESS_MS ms was not inside the window ($W_START ms)"
[ $((W_END - W_START)) -lt 6000 ] || fail "segments: window not cut short by the press"
[ "$(seg "$RESP" 4 start_ms)" != None ] || fail "segments: closing tts not played"
"${DC[@]}" logs softphone 2>/dev/null | grep -q '"dtmf"' || fail "segments: softphone sent no DTMF"

export LAB_DTMF=""
start_mode answer
RESP="$(seg_call "$SEG_ID-2")"
log "segments, no press: $RESP"
[ "$(field "$RESP" outcome)" = answered ] || fail "segments no press: expected answered"
[ "$(field "$RESP" error)" = None ] || fail "segments no press: unexpected error"
[ "$(field "$RESP" collected)" = "" ] || fail "segments no press: expected empty collected"
W_START="$(seg "$RESP" 3 start_ms)"; W_END="$(seg "$RESP" 3 end_ms)"
[ $((W_END - W_START)) -ge 7500 ] || fail "segments no press: window shorter than the timeout"

export LAB_HANGUP_AFTER_S="$(python3 -c "print(($CLIP_AT_MS + 1500) / 1000)")"
start_mode hangup
RESP="$(seg_call "$SEG_ID-3")"
log "segments, hang-up during the clip: $RESP"
[ "$(field "$RESP" outcome)" = answered ] || fail "segments hangup: expected answered"
[ "$(field "$RESP" error)" = hangup_during_message ] || fail "segments hangup: expected hangup_during_message"
[ "$(field "$RESP" collected)" = "" ] || fail "segments hangup: expected empty collected"
[ "$(seg "$RESP" 2 start_ms)" = None ] || fail "segments hangup: the question was reached"
export LAB_HANGUP_AFTER_S=1.5
if "${DC[@]}" logs telephony 2>/dev/null | grep -q "Beğendin"; then fail "segments: text in logs"; fi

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

log "PASS: answer (line), ignore -> no_answer, busy, hangup_during_message, inbound 9 + ack + restart, inbound 0#, segments (press 1, no press, hang-up in clip), unregistered -> unavailable"
