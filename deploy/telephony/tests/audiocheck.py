#!/usr/bin/env python3
"""Audio comparison helpers for the telephony regression and lab tests (stdlib only).

Envelope = RMS per 20 ms frame in dBFS-free linear units. Two signals "match" when, after
aligning their speech onsets (and searching a small lag window), the Pearson correlation of
their envelopes over the reference's speech span is high. This tolerates G.711 quantization,
jitter-buffer shifts and sample-rate differences, but not different words or missing audio.

CLI (used by lab/run-lab.sh):
  audiocheck.py compare --reference REF.wav --recording REC.wav --pre-silence-ms 1200 \
    [--skip-head-ms 100]     (outbound: what the callee heard; skip the answer click)
  audiocheck.py correlate --reference FIXTURE.wav --recording STORED.wav
                             (inbound: what Neith recorded from the caller)
prints one JSON line and exits 0 if all checks pass, 1 otherwise.
"""

import argparse
import array
import json
import math
import sys
import wave

FRAME_MS = 20
SILENCE_RMS = 0.01      # about -40 dBFS: near-silence (comfort noise, G.711 idle codes)
SPEECH_RMS = 0.03       # about -30 dBFS: clearly speech
MAX_LAG_FRAMES = 15


def read_wav(path):
    """(rate, mono float samples in [-1, 1]) for 16-bit PCM WAV."""
    with wave.open(path, "rb") as w:
        rate, channels, width = w.getframerate(), w.getnchannels(), w.getsampwidth()
        raw = w.readframes(w.getnframes())
    if width != 2:
        raise ValueError(f"{path}: expected 16-bit PCM")
    data = array.array("h")
    data.frombytes(raw)
    if sys.byteorder == "big":
        data.byteswap()
    if channels > 1:
        data = data[::channels]
    return rate, [s / 32768.0 for s in data]


def envelope(rate, samples, frame_ms=FRAME_MS):
    n = max(1, int(rate * frame_ms / 1000))
    out = []
    for i in range(0, len(samples) - n + 1, n):
        frame = samples[i:i + n]
        out.append(math.sqrt(sum(x * x for x in frame) / n))
    return out


def onset(env, threshold=SPEECH_RMS):
    for i, v in enumerate(env):
        if v >= threshold:
            return i
    return None


def last_active(env, threshold=SPEECH_RMS):
    for i in range(len(env) - 1, -1, -1):
        if env[i] >= threshold:
            return i
    return None


def pearson(a, b):
    n = min(len(a), len(b))
    if n < 2:
        return 0.0
    a, b = a[:n], b[:n]
    ma, mb = sum(a) / n, sum(b) / n
    cov = sum((x - ma) * (y - mb) for x, y in zip(a, b))
    va = math.sqrt(sum((x - ma) ** 2 for x in a))
    vb = math.sqrt(sum((y - mb) ** 2 for y in b))
    return cov / (va * vb) if va and vb else 0.0


def envelope_correlation(ref_env, rec_env, max_lag=MAX_LAG_FRAMES):
    """Best correlation of the reference speech span against the recording, aligning onsets
    and searching +-max_lag frames. Returns (correlation, lag_frames)."""
    r0, r1 = onset(ref_env), last_active(ref_env)
    c0 = onset(rec_env)
    if r0 is None or c0 is None:
        return 0.0, 0
    ref_span = ref_env[r0:r1 + 1]
    best = (-1.0, 0)
    for lag in range(-max_lag, max_lag + 1):
        start = c0 + lag
        if start < 0:
            continue
        seg = rec_env[start:start + len(ref_span)]
        if len(seg) < len(ref_span) * 0.95:
            continue
        corr = pearson(ref_span, seg)
        if corr > best[0]:
            best = (corr, lag)
    return best


def leading_quiet_ms(env, threshold=SILENCE_RMS, frame_ms=FRAME_MS):
    for i, v in enumerate(env):
        if v > threshold:
            return i * frame_ms
    return len(env) * frame_ms


def compare(reference, recording, pre_silence_ms, min_corr, skip_head_ms=0):
    rr, rs = read_wav(reference)
    cr, cs = read_wav(recording)
    ref_env, rec_env = envelope(rr, rs), envelope(cr, cs)
    corr, lag = envelope_correlation(ref_env, rec_env)
    skip = skip_head_ms // FRAME_MS
    quiet = skip * FRAME_MS + leading_quiet_ms(rec_env[skip:])
    ref_ms = int(len(rs) * 1000 / rr)
    rec_ms = int(len(cs) * 1000 / cr)
    checks = {
        "leading_silence": quiet >= pre_silence_ms - 200,
        "speech_matches": corr >= min_corr,
        "call_ended": ref_ms - 200 <= rec_ms <= ref_ms + 3000,
    }
    return {"ok": all(checks.values()), "checks": checks, "leading_quiet_ms": quiet,
            "correlation": round(corr, 4), "lag_ms": lag * FRAME_MS,
            "reference_ms": ref_ms, "recording_ms": rec_ms, "recording_rate": cr}


def correlate(reference, recording, min_corr):
    """Inbound check: the stored recording carries the caller's audio (envelope correlation
    against the played file) and is about as long as it."""
    rr, rs = read_wav(reference)
    cr, cs = read_wav(recording)
    corr, lag = envelope_correlation(envelope(rr, rs), envelope(cr, cs))
    ref_ms = int(len(rs) * 1000 / rr)
    rec_ms = int(len(cs) * 1000 / cr)
    checks = {"speech_matches": corr >= min_corr,
              "length": ref_ms - 1500 <= rec_ms <= ref_ms + 4000}
    return {"ok": all(checks.values()), "checks": checks, "correlation": round(corr, 4),
            "lag_ms": lag * FRAME_MS, "reference_ms": ref_ms, "recording_ms": rec_ms,
            "recording_rate": cr}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = parser.add_subparsers(dest="command", required=True)
    c = sub.add_parser("compare")
    c.add_argument("--reference", required=True)
    c.add_argument("--recording", required=True)
    c.add_argument("--pre-silence-ms", type=int, required=True)
    c.add_argument("--min-correlation", type=float, default=0.9)
    c.add_argument("--skip-head-ms", type=int, default=0)
    k = sub.add_parser("correlate")
    k.add_argument("--reference", required=True)
    k.add_argument("--recording", required=True)
    k.add_argument("--min-correlation", type=float, default=0.9)
    args = parser.parse_args(argv)
    if args.command == "correlate":
        result = correlate(args.reference, args.recording, args.min_correlation)
    else:
        result = compare(args.reference, args.recording, args.pre_silence_ms,
                         args.min_correlation, args.skip_head_ms)
    print(json.dumps(result))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
