# Neith telephony service (M4/M5, ADR 009 and 011): Asterisk 20 + Piper Turkish TTS +
# espeak-ng fallback (+ an optional cloud TTS connector) + sox, and the neith-telephony daemon
# (Unix socket, NDJSON; outbound calls, inbound recordings). Started from the
# 2026-10-31 spike in deploy/pbx-spike/.
#
# Every downloaded artifact is pinned by SHA-256; the build fails on any mismatch.
FROM ubuntu:24.04 AS fetch
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*
ARG PIPER_URL=https://github.com/rhasspy/piper/releases/download/2023.11.14-2/piper_linux_x86_64.tar.gz
ARG PIPER_SHA256=a50cb45f355b7af1f6d758c1b360717877ba0a398cc8cbe6d2a7a3a26e225992
ARG VOICE=tr_TR-fahrettin-medium
ARG VOICE_URL=https://huggingface.co/rhasspy/piper-voices/resolve/v1.0.0/tr/tr_TR/fahrettin/medium
ARG VOICE_ONNX_SHA256=39081c47270180e8a0dfac69b07bf329fb6d039fcc1279dbe26c2daf2848b190
ARG VOICE_JSON_SHA256=93741b234acc5f123430a0e343f619e01cfda6b1dc0970ee80bce7da22b1a09b
WORKDIR /fetch
RUN curl -fsSL -o piper.tar.gz "$PIPER_URL" \
    && curl -fsSL -o "$VOICE.onnx" "$VOICE_URL/$VOICE.onnx" \
    && curl -fsSL -o "$VOICE.onnx.json" "$VOICE_URL/$VOICE.onnx.json" \
    && printf '%s  piper.tar.gz\n%s  %s.onnx\n%s  %s.onnx.json\n' \
         "$PIPER_SHA256" "$VOICE_ONNX_SHA256" "$VOICE" "$VOICE_JSON_SHA256" "$VOICE" \
       | sha256sum -c - \
    && mkdir -p /opt/neith-voice && tar -xzf piper.tar.gz -C /opt \
    && mv "$VOICE.onnx" /opt/neith-voice/voice.onnx \
    && mv "$VOICE.onnx.json" /opt/neith-voice/voice.onnx.json \
    && echo "$VOICE $VOICE_ONNX_SHA256" > /opt/neith-voice/VOICE

FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
      asterisk espeak-ng sox libsox-fmt-base python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=fetch /opt/piper /opt/piper
COPY --from=fetch /opt/neith-voice /opt/neith-voice
COPY asterisk/ /opt/neith-asterisk/
COPY entrypoint.sh /entrypoint.sh
COPY neith-telephony.py /opt/neith-telephony/neith-telephony.py
COPY tests/ /opt/neith-telephony/tests/
RUN chmod +x /entrypoint.sh /opt/neith-telephony/neith-telephony.py \
    && mkdir -p /usr/share/asterisk/sounds/neith /var/lib/neith-astdb /var/spool/neith-in
ENTRYPOINT ["/entrypoint.sh"]
