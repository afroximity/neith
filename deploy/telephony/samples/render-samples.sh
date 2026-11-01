#!/bin/bash
# Renders the owner's ear-test samples and the regression fixture with the pinned pipeline.
# Run from the repo root (builds the image if needed):
#   docker build -t neith-telephony:lab deploy/telephony
#   docker run --rm --entrypoint /work/samples/render-samples.sh -u "$(id -u):$(id -g)" \
#     -v "$PWD/deploy/telephony:/work" neith-telephony:lab
set -euo pipefail
T=/opt/neith-telephony/neith-telephony.py
OUT=/work/samples
TEXT="Merhaba Oğuzhan. Ben Neith. Saat dokuz buçuk. Yazıcıda yeni bir not var, hava bugün açık ve on sekiz derece."
for preset in plain robot-1 robot-2 robot-3; do
  python3 "$T" render --preset "$preset" --pre-silence-ms 500 --text "$TEXT" --out "$OUT/piper-$preset.wav"
done
python3 "$T" render --engine espeak --preset plain --pre-silence-ms 500 --text "$TEXT" --out "$OUT/espeak-plain.wav"
python3 "$T" render --engine espeak --preset robot-1 --pre-silence-ms 500 --text "$TEXT" --out "$OUT/espeak-robot-1.wav"
# Atmosphere profiles (ADR 011): the same robot-1 sentence as a call would sound with each
# line profile, and what the owner hears after lifting the handset (intro, a few seconds of
# the bed, the end click).
for atmo in none line old-line ominous; do
  python3 "$T" render --preset robot-1 --pre-silence-ms 1200 --atmosphere "$atmo" \
    --seed sample --text "$TEXT" --out "$OUT/atmosphere-$atmo.wav"
  tmp="$(mktemp -d)"
  python3 "$T" render-inbound --atmosphere "$atmo" --out-dir "$tmp"
  sox "$tmp/in-intro.wav" "$tmp/in-bed.wav" "$tmp/in-end.wav" "$tmp/all.wav"
  # intro (1.6 s) + 4 s of bed, then the end click
  sox "$tmp/all.wav" "$tmp/head.wav" trim 0 5.6
  sox "$tmp/head.wav" "$tmp/in-end.wav" "$OUT/inbound-$atmo.wav"
  rm -rf "$tmp"
done
if [ "${1:-}" = "--fixture" ]; then
  FIXTURE_TEXT="Merhaba Oğuzhan. Ben Neith. Saat dokuz, hava açık."
  python3 "$T" render --preset robot-1 --pre-silence-ms 1200 --text "$FIXTURE_TEXT" \
    --out /work/tests/fixtures/merhaba-robot-1.wav
  for atmo in line old-line ominous; do
    python3 "$T" render --preset robot-1 --pre-silence-ms 1200 --atmosphere "$atmo" \
      --seed fixture --text "$FIXTURE_TEXT" --out "/work/tests/fixtures/merhaba-robot-1-$atmo.wav"
  done
fi
