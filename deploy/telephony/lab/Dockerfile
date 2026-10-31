# Lab softphone `lab-1`: baresip (Ubuntu 24.04 package) driven by softphone.py.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
      baresip-core python3 \
    && rm -rf /var/lib/apt/lists/*
COPY softphone.py /opt/lab/softphone.py
ENTRYPOINT ["python3", "-u", "/opt/lab/softphone.py"]
