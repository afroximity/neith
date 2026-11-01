# Neith search and fetch service (ADR 017): the neith-search daemon, Python standard library
# only (no third-party packages), on the same digest-pinned base image as the STT service.
FROM python:3.12-slim-bookworm@sha256:e697c81897302a4c4333bade000d98038fbb21eb064f8ee1fd42d02ebcd9d337

ENV PYTHONDONTWRITEBYTECODE=1 \
    PYTHONUNBUFFERED=1
COPY neith-search.py /opt/neith-search/
COPY tests/ /opt/neith-search/tests/
RUN chmod 0755 /opt/neith-search/neith-search.py
# Runs as NEITH_UID:NEITH_GID (compose `user:`), so the socket belongs to the owner.
ENTRYPOINT ["python3", "/opt/neith-search/neith-search.py"]
CMD ["serve"]
