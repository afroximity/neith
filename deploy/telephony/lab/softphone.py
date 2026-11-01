#!/usr/bin/env python3
"""Lab softphone (test double for the Harel phone): baresip registered as `lab-1`, driven over
baresip's ctrl_tcp interface (netstring JSON).

Modes (env NEITH_LAB_MODE):
  answer  accept each incoming call after NEITH_LAB_ANSWER_DELAY_S seconds; the decoded call
          audio is recorded and moved to /recordings/<UTC timestamp>.wav when the call ends;
          with NEITH_LAB_DTMF set, send those digits NEITH_LAB_DTMF_AT_S seconds after answer
          (segmented calls, ADR 019)
  ignore  never answer (the caller's ring timeout ends the call -> no_answer)
  busy    reject each incoming call immediately (baresip sends 486 -> busy)
  hangup  answer like `answer`, then hang up after NEITH_LAB_HANGUP_AFTER_S seconds
          (mid-message -> answered with error hangup_during_message)
  dial    the owner's side of an inbound call (ADR 011): once registered, dial
          NEITH_LAB_DIAL (default 700) with NEITH_LAB_PLAY_FILE as the microphone, send the
          DTMF digits NEITH_LAB_DTMF starting NEITH_LAB_DTMF_AT_S seconds after answer, and
          hang up after NEITH_LAB_HANGUP_AFTER_S seconds (unless Neith ends the call first)

Every event the controller acts on is printed as one JSON line on stdout; finished
recordings are also appended to /recordings/calls.jsonl.
"""

import glob
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time
import wave

MODE = os.environ.get("NEITH_LAB_MODE", "answer")
ANSWER_DELAY_S = float(os.environ.get("NEITH_LAB_ANSWER_DELAY_S", "2"))
HANGUP_AFTER_S = float(os.environ.get("NEITH_LAB_HANGUP_AFTER_S", "1.5"))
PASSWORD = os.environ["NEITH_LAB_SIP_PASSWORD"]
REGISTRAR = os.environ.get("NEITH_LAB_REGISTRAR", "127.0.0.1:5060")
LISTEN = os.environ.get("NEITH_LAB_SIP_LISTEN", "127.0.0.1:5070")
CTRL = os.environ.get("NEITH_LAB_CTRL", "127.0.0.1:5075")
RTP_PORTS = os.environ.get("NEITH_LAB_RTP_PORTS", "10400-10499")
RECORDINGS = os.environ.get("NEITH_LAB_RECORDINGS", "/recordings")
DIAL = os.environ.get("NEITH_LAB_DIAL", "700")
PLAY_FILE = os.environ.get("NEITH_LAB_PLAY_FILE", "")
DTMF = os.environ.get("NEITH_LAB_DTMF", "")
DTMF_AT_S = float(os.environ.get("NEITH_LAB_DTMF_AT_S", "0.6"))
CONF = "/tmp/baresip"
DUMPS = os.path.join(CONF, "dumps")


def emit(**fields):
    print(json.dumps({"ts": time.time(), "mode": MODE, **fields}), flush=True)


def write_config():
    os.makedirs(DUMPS, exist_ok=True)
    silence = os.path.join(CONF, "silence.wav")
    with wave.open(silence, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(8000)
        # aufile hangs up at end of file, so the source must outlast any call (max_call_s).
        w.writeframes(b"\x00\x00" * 8000 * 660)
    source = PLAY_FILE if MODE == "dial" else silence
    config = f"""poll_method epoll
sip_listen {LISTEN}
call_local_timeout 300
call_max_calls 4
audio_player alsa,null
audio_source aufile,{source}
audio_alert alsa,null
rtp_ports {RTP_PORTS}
net_interface 127.0.0.1
module_path /usr/lib/baresip/modules
module g711.so
module aufile.so
module alsa.so
module sndfile.so
module_app account.so
module_app menu.so
module_app ctrl_tcp.so
snd_path {DUMPS}
ctrl_tcp_listen {CTRL}
"""
    with open(os.path.join(CONF, "config"), "w") as f:
        f.write(config)
    with open(os.path.join(CONF, "accounts"), "w") as f:
        f.write(f"<sip:lab-1@{REGISTRAR};transport=udp>;auth_pass={PASSWORD};"
                f"answermode=manual;regint=60;ptime=20;audio_codecs=PCMU\n")
    os.chmod(os.path.join(CONF, "accounts"), 0o600)


class Ctrl:
    def __init__(self, addr):
        host, port = addr.rsplit(":", 1)
        end = time.time() + 20
        while True:
            try:
                self.sock = socket.create_connection((host, int(port)), timeout=2)
                break
            except OSError:
                if time.time() > end:
                    raise
                time.sleep(0.2)
        self.sock.settimeout(None)
        self.buf = b""
        self.lock = threading.Lock()

    def send(self, command, params=""):
        body = json.dumps({"command": command, "params": params, "token": command}).encode()
        with self.lock:
            self.sock.sendall(str(len(body)).encode() + b":" + body + b",")

    def messages(self):
        while True:
            while b":" not in self.buf:
                chunk = self.sock.recv(65536)
                if not chunk:
                    return
                self.buf += chunk
            length, rest = self.buf.split(b":", 1)
            n = int(length)
            while len(rest) < n + 1:
                chunk = self.sock.recv(65536)
                if not chunk:
                    return
                rest += chunk
            body, self.buf = rest[:n], rest[n + 1:]
            try:
                yield json.loads(body.decode("utf-8", "replace"))
            except ValueError:
                continue


def collect_recording(started):
    """Moves the decoded-audio dump of the finished call to RECORDINGS."""
    time.sleep(0.5)
    dumps = sorted(glob.glob(os.path.join(DUMPS, "*dec*.wav")), key=os.path.getmtime)
    if not dumps:
        emit(action="recording_missing")
        return
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(started))
    target = os.path.join(RECORDINGS, f"{stamp}.wav")
    shutil.move(dumps[-1], target)
    for leftover in glob.glob(os.path.join(DUMPS, "*.wav")):
        os.unlink(leftover)
    with open(os.path.join(RECORDINGS, "calls.jsonl"), "a") as f:
        f.write(json.dumps({"recording": os.path.basename(target), "answered_at": started})
                + "\n")
    emit(action="recorded", file=os.path.basename(target))


def main():
    os.makedirs(RECORDINGS, exist_ok=True)
    write_config()
    proc = subprocess.Popen(["baresip", "-f", CONF], stdin=subprocess.DEVNULL,
                            stdout=sys.stderr, stderr=sys.stderr)
    ctrl = Ctrl(CTRL)
    emit(action="ready")
    answered_at = None
    dialled = False
    for msg in ctrl.messages():
        if not msg.get("event"):
            continue
        kind = msg.get("type")
        if kind in ("REGISTER_OK", "REGISTER_FAIL"):
            emit(action=kind.lower())
            if MODE == "dial" and kind == "REGISTER_OK" and not dialled:
                dialled = True
                host = REGISTRAR.split(":")[0]
                ctrl.send("dial", f"sip:{DIAL}@{REGISTRAR}" if host else DIAL)
                emit(action="dialling", number=DIAL)
        elif kind == "CALL_INCOMING":
            emit(action="incoming", peer=msg.get("peeruri"))
            if MODE == "busy":
                ctrl.send("hangup")
                emit(action="rejected")
            elif MODE in ("answer", "hangup"):
                def accept():
                    time.sleep(ANSWER_DELAY_S)
                    ctrl.send("accept")
                threading.Thread(target=accept, daemon=True).start()
        elif kind == "CALL_ESTABLISHED":
            answered_at = time.time()
            emit(action="established")
            if MODE == "dial":
                def owner_speaks():
                    time.sleep(DTMF_AT_S)
                    for digit in DTMF:
                        ctrl.send("sndcode", digit)
                        emit(action="dtmf", digit=digit)
                        time.sleep(0.4)
                    time.sleep(max(0.0, HANGUP_AFTER_S - DTMF_AT_S - 0.4 * len(DTMF)))
                    ctrl.send("hangup")
                    emit(action="hung_up")
                threading.Thread(target=owner_speaks, daemon=True).start()
            if MODE in ("answer", "hangup") and DTMF:
                def press():
                    time.sleep(DTMF_AT_S)
                    for digit in DTMF:
                        ctrl.send("sndcode", digit)
                        emit(action="dtmf", digit=digit)
                        time.sleep(0.4)
                threading.Thread(target=press, daemon=True).start()
            if MODE == "hangup":
                def hang_up():
                    time.sleep(HANGUP_AFTER_S)
                    ctrl.send("hangup")
                    emit(action="hung_up")
                threading.Thread(target=hang_up, daemon=True).start()
        elif kind == "CALL_CLOSED":
            emit(action="closed", reason=msg.get("param"))
            if MODE == "answer" and answered_at is not None:
                collect_recording(answered_at)
            answered_at = None
    proc.wait()
    return proc.returncode


if __name__ == "__main__":
    sys.exit(main())
