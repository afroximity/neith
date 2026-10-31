# Telephone spike (2026-10-31): Asterisk on the host network so the HT802 on the
# device LAN can register to 10.10.10.1. Not milestone code; M4 decides the real shape.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
      asterisk espeak-ng sox libsox-fmt-all ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY asterisk/ /opt/neith-asterisk/
COPY entrypoint.sh /entrypoint.sh
RUN chmod +x /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
