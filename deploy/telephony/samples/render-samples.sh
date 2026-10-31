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
if [ "${1:-}" = "--fixture" ]; then
  python3 "$T" render --preset robot-1 --pre-silence-ms 1200 \
    --text "Merhaba Oğuzhan. Ben Neith. Saat dokuz, hava açık." \
    --out /work/tests/fixtures/merhaba-robot-1.wav
fi
