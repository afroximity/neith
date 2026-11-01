# Neith media service (ADR 018): ffmpeg + sox for the clip chain, yt-dlp (opt-in source) and the
# neith-media daemon (Unix socket, NDJSON). Python packages pinned by SHA-256 (requirements.txt),
# base image pinned by digest.
FROM python:3.12-slim-bookworm@sha256:e697c81897302a4c4333bade000d98038fbb21eb064f8ee1fd42d02ebcd9d337

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    PIP_DISABLE_PIP_VERSION_CHECK=1

RUN apt-get update && apt-get install -y --no-install-recommends ffmpeg sox ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY requirements.txt /opt/neith-media/
RUN python3 -m venv /opt/venv \
    && /opt/venv/bin/pip install --no-cache-dir --require-hashes --only-binary=:all: --no-deps \
         -r /opt/neith-media/requirements.txt

COPY entrypoint.sh /entrypoint.sh
COPY neith-media.py /opt/neith-media/
COPY tests/ /opt/neith-media/tests/
RUN chmod +x /entrypoint.sh /opt/neith-media/neith-media.py
ENV PATH=/opt/venv/bin:$PATH
ENTRYPOINT ["/entrypoint.sh"]
