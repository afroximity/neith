# Neith speech-to-text service (ADR 012): neith-stt daemon with the faster-whisper engine
# (CTranslate2) and the openai-compatible HTTP engine. Python dependencies are pinned by
# SHA-256 (requirements*.txt); models are pinned by revision + SHA-256 (models.json) and
# downloaded into the `models` volume on first start, not baked into the image.
#
# STT_CUDA=1 adds the CUDA 12 cuBLAS libraries for GPU inference (compose.gpu.yaml); the image
# then still falls back to the CPU when no GPU is passed through.
FROM python:3.12-slim-bookworm@sha256:e697c81897302a4c4333bade000d98038fbb21eb064f8ee1fd42d02ebcd9d337

ARG STT_CUDA=0
ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1 \
    PIP_DISABLE_PIP_VERSION_CHECK=1 \
    HF_HUB_OFFLINE=1 \
    LD_LIBRARY_PATH=/opt/venv/lib/python3.12/site-packages/nvidia/cublas/lib

COPY requirements.txt requirements-cuda.txt /opt/neith-stt/
RUN python3 -m venv /opt/venv \
    && /opt/venv/bin/pip install --no-cache-dir --require-hashes --only-binary=:all: \
         -r /opt/neith-stt/requirements.txt \
    && if [ "$STT_CUDA" = "1" ]; then \
         /opt/venv/bin/pip install --no-cache-dir --require-hashes --only-binary=:all: \
           --no-deps -r /opt/neith-stt/requirements-cuda.txt; \
       fi \
    && mkdir -p /models

COPY entrypoint.sh /entrypoint.sh
COPY neith-stt.py models.json /opt/neith-stt/
COPY tests/ /opt/neith-stt/tests/
RUN chmod +x /entrypoint.sh /opt/neith-stt/neith-stt.py
ENV PATH=/opt/venv/bin:$PATH
ENTRYPOINT ["/entrypoint.sh"]
