#!/usr/bin/env python3
"""Isolated M0/M1-05/M1-06/M2-01/M2-02/M2-03..08/M4/phone batch 2/jobs acceptance, repeated twice. Keeps evidence under var/acceptance-* ."""
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import threading
import time
import uuid

# M0/M1 blocks run with the M2 policy relaxed: no quiet hours (quiet_start =
# quiet_end), novelty off, a budget the blocks cannot reach. The last block
# switches to a strict config around the current time.
RELAXED = """[schedule]
timezone = "UTC"
quiet_start = "00:00"
quiet_end = "00:00"
heartbeat_minutes = 1
[budget]
autonomous_per_day = 1000
[novelty]
window_hours = 0
[behaviours]
daily_summary = false
"""
NOT_HEARTBEAT = "json_extract(body,'$.event_type') != 'heartbeat.tick'"
# M4: the simulator plus the softphone call instrument, against the fake
# telephony daemon below (socket /run/neith/telephony.sock in the container).
CALL_INSTRUMENTS = """[[instrument]]
id = "simulated-printer-1"
channel_class = "print_public"
driver = { kind = "text-preview", columns = 32 }
transport = { kind = "file" }

[[instrument]]
id = "lab-1"
channel_class = "call"
driver = { kind = "speech", preset = "robot-1", pre_silence_ms = 1200, ring_timeout_s = 5, max_call_s = 20 }
transport = { kind = "telephony", endpoint = "lab-1" }
retry = { backoff_s = [1] }
"""
# Phone batch 2 (ADR 014): one printer serving both print classes (the owner's
# explicit opt-in), plus the softphone line the fake inbox recordings come from.
PHONE_INSTRUMENTS = """[[instrument]]
id = "simulated-printer-1"
channel_classes = ["print_public", "print_private"]
role = "the only printer"
driver = { kind = "text-preview", columns = 32 }
transport = { kind = "file" }

[[instrument]]
id = "lab-1"
channel_class = "call"
role = "the softphone"
driver = { kind = "speech", preset = "robot-1", pre_silence_ms = 1200, ring_timeout_s = 5, max_call_s = 20 }
transport = { kind = "telephony", endpoint = "lab-1" }
"""
# No quiet hours, inbound on, the STT socket, immediate `soon` replies, no
# silence or echo dice, so the block runs in seconds.
PHONE_CONFIG = """[schedule]
timezone = "UTC"
quiet_start = "00:00"
quiet_end = "00:00"
heartbeat_minutes = 1
[budget]
autonomous_per_day = 1000
[novelty]
window_hours = 0
[behaviours]
daily_summary = false
[telephony]
inbound = true
poll_s = 1
atmosphere = "old-line"
[stt]
connector = "service"
timeout_s = 10
[disposition]
silence_p = 0
echo_p = 0
soon_minutes = [0, 0]
"""

def bind_unix(directory, name):
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    # Bind by relative name: the absolute host path can exceed sun_path.
    cwd = os.getcwd()
    os.chdir(directory)
    try:
        sock.bind(name)
    finally:
        os.chdir(cwd)
    (directory / name).chmod(0o600)
    sock.listen(8)
    return sock

def read_line(conn):
    data = b''
    while not data.endswith(b'\n'):
        chunk = conn.recv(4096)
        if not chunk:
            break
        data += chunk
    return data

class FakeStt:
    """Host-side stand-in for the STT service (spec interface 3): checks the
    recording exists under the recordings root and returns a fixed transcript."""
    def __init__(self, directory, recordings):
        self.requests = []
        self.recordings = recordings
        self.path = directory / 'stt.sock'
        self.sock = bind_unix(directory, 'stt.sock')
        threading.Thread(target=self.serve, daemon=True).start()
    def serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                try:
                    request = json.loads(read_line(conn))
                except ValueError:
                    continue
                self.requests.append(request)
                found = (self.recordings / request.get('path', '')).is_file()
                response = {'id': request.get('id'), 'ok': found, 'language': 'tr', 'audio_ms': 9000,
                            'duration_ms': 300, 'engine': 'fake-stt', 'model': 'none',
                            'error': None if found else 'not_found', 'usage': {'cost_usd': None},
                            'text': 'PHONE_SENTINEL kapı açık kaldı' if found else None}
                conn.sendall((json.dumps(response) + '\n').encode())
    def close(self):
        self.sock.close()
        self.path.unlink(missing_ok=True)

class FakeTelephony:
    """Host-side stand-in for `neith-telephony` (ADR 009/010 protocol): one NDJSON
    request per connection. Text containing NOANSWER rings out; anything else is
    answered. Never places a call. `inbox`/`ack` serve `items` until acknowledged."""
    def __init__(self, directory):
        self.requests = []
        self.items = []
        self.acked = set()
        self.path = directory / 'telephony.sock'
        self.sock = bind_unix(directory, 'telephony.sock')
        threading.Thread(target=self.serve, daemon=True).start()
    def serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                try:
                    request = json.loads(read_line(conn))
                except ValueError:
                    continue
                self.requests.append(request)
                if request.get('op') == 'inbox':
                    response = {'ok': True, 'items': [i for i in self.items if i['id'] not in self.acked]}
                elif request.get('op') == 'ack':
                    self.acked.add(request.get('id'))
                    response = {'ok': True}
                elif request.get('op') == 'health':
                    response = {'ok': True, 'registered': {'lab-1': True, 'ht802-1': False}, 'engine': 'fake'}
                else:
                    answered = 'NOANSWER' not in request.get('text', '')
                    response = {'id': request.get('id'), 'outcome': 'answered' if answered else 'no_answer',
                                'ring_ms': 1000, 'talk_ms': 3000 if answered else 0, 'audio_sha256': '0' * 64,
                                'audio_ms': 2500, 'error': None}
                conn.sendall((json.dumps(response) + '\n').encode())
    def close(self):
        self.sock.close()
        self.path.unlink(missing_ok=True)

class FakeService:
    """Host-side stand-in for the search (interface 3) or media (interface 4)
    service: one NDJSON request per connection, answered by `handler`."""
    def __init__(self, directory, name, handler):
        self.requests = []
        self.handler = handler
        self.path = directory / name
        self.sock = bind_unix(directory, name)
        threading.Thread(target=self.serve, daemon=True).start()
    def serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                try:
                    request = json.loads(read_line(conn))
                except ValueError:
                    continue
                self.requests.append(request)
                conn.sendall((json.dumps(self.handler(request)) + '\n').encode())
    def close(self):
        self.sock.close()
        self.path.unlink(missing_ok=True)

def fake_search(request):
    if request.get('op') == 'search':
        return {'ok': True, 'backend': 'fake', 'results': [
            {'title': f'TOOL_RESULT {i}', 'url': f'https://example.org/{i}', 'snippet': 'yağmur', 'engine': 'fake'}
            for i in range(8)]}
    if request.get('op') == 'fetch':
        return {'ok': True, 'url': request.get('url'), 'title': 'Sayfa', 'text': 'metin ' * 2000,
                'fetched_at': '2026-11-01T12:00:00Z'}
    return {'ok': True}

def fake_media(request):
    if request.get('op') == 'clip':
        return {'ok': True, 'clip_id': 'acc-clip-1', 'path': 'acc/acc-clip-1.wav', 'title': 'Kuzu Kuzu',
                'artist': 'Tarkan', 'source': 'local', 'duration_ms': 30000, 'start_ms': 40000}
    return {'ok': True}

ROOT = Path(__file__).resolve().parents[1]
# Override when several checkouts run acceptance at once, so each tests its own build.
IMAGE = os.environ.get('NEITH_ACCEPTANCE_IMAGE', 'neith-m0-acceptance')

def run(args, **kwargs):
    kwargs.setdefault('timeout', 180)
    return subprocess.run(args, cwd=ROOT, text=True, check=True, **kwargs)

def scenario(number):
    root = ROOT / 'var' / f'acceptance-{uuid.uuid4().hex[:12]}'
    state, output = root / 'state', root / 'output'
    state.mkdir(parents=True, mode=0o700)
    output.mkdir(mode=0o700)
    conf = root / 'config'
    conf.mkdir(mode=0o700)
    run_dir = root / 'run'
    run_dir.mkdir(mode=0o700)
    recordings = root / 'recordings'
    recordings.mkdir(mode=0o700)
    telephony = stt = None
    (conf / 'neith.toml').write_text(RELAXED)
    config = root / 'compose.json'
    config.write_text(json.dumps({'services': {'neith': {
        'image': IMAGE,
        'user': f'{os.getuid()}:{os.getgid()}',
        'environment': {'NEITH_DB': '/state/neith.db', 'NEITH_OUTPUT': '/output', 'NEITH_PROVIDER': 'fake',
                        'NEITH_CONFIG': '/config/neith.toml', 'NEITH_INSTRUMENTS': '/config/instruments.toml',
                        'NEITH_RECORDINGS': '/recordings'},
        'volumes': [f'{state}:/state', f'{output}:/output', f'{conf}:/config:ro', f'{run_dir}:/run/neith',
                    f'{recordings}:/recordings'],
        'read_only': True,
        'cap_drop': ['ALL'], 'security_opt': ['no-new-privileges:true'],
        'healthcheck': {'test': ['CMD', 'machinectl', 'health'], 'interval': '1s', 'timeout': '12s', 'retries': 15},
        'stop_grace_period': '1s'
    }}}))
    compose = ['docker', 'compose', '-p', root.name, '-f', str(config)]
    evidence = []
    def dc(*args, **kwargs):
        return run(compose + list(args), **kwargs)
    def ctl(*args, data=None):
        result = dc('exec', '-T', 'neith', 'machinectl', *args, input=data, capture_output=True)
        if result.stdout.strip():
            evidence.append(result.stdout.strip())
            return json.loads(result.stdout)
    def ctl_lines(*args):
        result = dc('exec', '-T', 'neith', 'machinectl', *args, capture_output=True)
        evidence.append(result.stdout.strip())
        return [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
    def inject(event):
        return ctl('inject', '-', data=json.dumps(event))
    def wait_state(event_id, expected):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            status = ctl('status')
            rows = [e for e in status['events'] if e['event_id'] == event_id]
            if rows and rows[0]['state'] == expected:
                return rows[0]
            time.sleep(.2)
        raise AssertionError(f'{event_id} did not reach {expected}')
    event = json.loads((ROOT / 'patterns/manual-observation/event.json').read_text())
    try:
        dc('up', '-d', '--wait', capture_output=True)
        ctl('pause')
        assert inject(event)['result'] == 'recorded'
        assert wait_state(event['event_id'], 'pending')['attempts'] == 0
        assert not list(output.iterdir())
        # A real process kill and container removal, while queue and pause are durable.
        dc('kill', '-s', 'SIGKILL', 'neith', capture_output=True)
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        assert ctl('status')['paused'] is True
        assert ctl('status')['memory_records'] == 1
        assert wait_state(event['event_id'], 'pending')['attempts'] == 0
        ctl('resume')
        assert wait_state(event['event_id'], 'delivered')['attempts'] == 1
        assert inject(event)['result'] == 'deduplicated'
        jobs = list(output.glob('*/print.txt'))
        assert len(jobs) == 1
        assert jobs[0].read_text() == (ROOT / 'scenarios/fixtures/manual-observation.txt').read_text()
        receipt = json.loads(jobs[0].with_name('receipt.json').read_text())
        assert receipt['event_id'] == event['event_id']
        assert receipt['adapter_id'] == 'simulated-printer-1'
        private = dict(event, event_id=str(uuid.uuid4()), privacy='private', payload={'message': 'PRIVATE_SENTINEL'})
        inject(private)
        assert wait_state(private['event_id'], 'suppressed')['attempts'] == 0
        assert 'PRIVATE_SENTINEL' not in json.dumps(ctl('status'))
        # Real permission failure, repaired explicitly; source and attempt survive.
        output.chmod(0o500)
        failed = dict(event, event_id=str(uuid.uuid4()))
        inject(failed)
        assert wait_state(failed['event_id'], 'failed')['attempts'] == 1
        output.chmod(0o700)
        assert ctl('retry', failed['event_id'])['queued'] is True
        assert wait_state(failed['event_id'], 'delivered')['attempts'] == 2
        assert len(list(output.glob('*/print.txt'))) == 2
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        assert inject(event)['result'] == 'deduplicated'
        assert ctl('status')['memory_records'] == 3
        assert len(list(output.glob('*/print.txt'))) == 2
        # M1-05: a job left `dispatching` by a dead worker becomes a dead letter, not a resend.
        in_doubt = dict(event, event_id=str(uuid.uuid4()))
        inject(in_doubt)
        assert wait_state(in_doubt['event_id'], 'delivered')['attempts'] == 1
        before = set(output.iterdir())
        dc('down', capture_output=True)
        # Stands in for a kill mid-send; the Compose simulator cannot stall long enough.
        with sqlite3.connect(state / 'neith.db') as db:
            db.execute("update events set state='dispatching', dispatch_started=?, receipt=null where event_id=?",
                       (time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()), in_doubt['event_id']))
        db.close()
        dc('up', '-d', '--wait', capture_output=True)
        started = dc('logs', '--no-color', capture_output=True).stdout
        assert '"schema_version":7' in started and '"provider":"fake"' in started and '"runtime_config":"file"' in started and '"dead_letter":1' in started
        row = wait_state(in_doubt['event_id'], 'dead_letter')
        assert row['attempts'] == 2 and row['last_error'] == 'in_doubt'
        time.sleep(1)
        assert set(output.iterdir()) == before
        replay = ctl('replay', in_doubt['event_id'])
        assert replay['queued'] is True and replay['delivery_id'] != in_doubt['event_id']
        assert wait_state(in_doubt['event_id'], 'delivered')['attempts'] == 3
        new = set(output.iterdir()) - before
        assert len(new) == 1 and next(iter(new)).name.endswith(replay['delivery_id'])
        assert ctl('retry', in_doubt['event_id'])['queued'] is False
        logs = dc('logs', '--no-color', capture_output=True).stdout
        assert 'PRIVATE_SENTINEL' not in logs
        with sqlite3.connect(state / 'neith.db') as db:
            assert db.execute(f'select count(*) from events where {NOT_HEARTBEAT}').fetchone()[0] == 4
            assert db.execute('select count(*) from attempts').fetchone()[0] == 6
            assert db.execute('select count(*) from memory').fetchone()[0] == 4
            original = json.loads(db.execute('select body from events where event_id=?', (failed['event_id'],)).fetchone()[0])
            assert original == failed
        # Host-side inspection must not break a long-lived worker's next transaction.
        after_inspection = dict(event, event_id=str(uuid.uuid4()))
        inject(after_inspection)
        assert wait_state(after_inspection['event_id'], 'delivered')['attempts'] == 1
        ctl('health')
        assert len(list(output.glob('*/print.txt'))) == 5
        # M1-06: a disabled instrument holds jobs as pending, across a restart.
        sim = ctl('status')['instruments'][0]
        assert sim['id'] == 'simulated-printer-1' and sim['physical'] is False and sim['delivery_enabled'] is True
        assert sim['budget']['per_hour'] is None and sim['budget']['next_slot_at'] is None
        assert ctl('delivery', 'disable', 'simulated-printer-1') == {
            'action': 'delivery_disable', 'instrument': 'simulated-printer-1', 'delivery_enabled': False}
        gated = dict(event, event_id=str(uuid.uuid4()))
        before = set(output.iterdir())
        assert inject(gated)['result'] == 'recorded'
        time.sleep(1)
        row = wait_state(gated['event_id'], 'pending')
        assert row['waiting'] == 'delivery_disabled' and row['attempts'] == 0
        assert set(output.iterdir()) == before
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        time.sleep(1)
        row = wait_state(gated['event_id'], 'pending')
        assert row['waiting'] == 'delivery_disabled' and row['attempts'] == 0
        assert set(output.iterdir()) == before
        gate = ctl('delivery')['instruments'][0]
        assert gate['delivery_enabled'] is False and gate['source'] == 'setting'
        assert ctl('delivery', 'enable', 'simulated-printer-1')['delivery_enabled'] is True
        assert wait_state(gated['event_id'], 'delivered')['attempts'] == 1
        time.sleep(1)
        assert len(set(output.iterdir()) - before) == 1
        # Audit: a re-injected event leaves one `suppressed_duplicate` row, no content.
        assert inject(event)['result'] == 'deduplicated'
        audit = ctl_lines('audit')
        dups = [a for a in audit if a['action'] == 'suppressed_duplicate' and a['event_id'] == event['event_id']]
        assert len(dups) == 3
        assert [a['action'] for a in audit if a['action'].startswith('delivery_')] == ['delivery_disabled', 'delivery_enabled']
        assert 'PRIVATE_SENTINEL' not in json.dumps(audit)
        assert len(ctl_lines('audit', '2')) == 2
        with sqlite3.connect(state / 'neith.db') as db:
            assert db.execute(f'select count(*) from events where {NOT_HEARTBEAT}').fetchone()[0] == 6
            assert db.execute('select count(*) from attempts').fetchone()[0] == 8
            assert db.execute('select count(*) from memory').fetchone()[0] == 6
            assert db.execute("select count(*) from audit where action not in ('heartbeat', 'retention')").fetchone()[0] == 10
            assert db.execute("select count(*) from audit where action = 'retention'").fetchone()[0] >= 1
            assert db.execute('pragma user_version').fetchone()[0] == 7
        db.close()
        assert len(list(output.glob('*/print.txt'))) == 6
        assert 'PRIVATE_SENTINEL' not in dc('logs', '--no-color', capture_output=True).stdout
        # M2-03/M2-07: an owner message is worded by the provider (`fake`) in the
        # compose step, printed once, and traced in provider_calls.
        before = set(output.iterdir())
        reply = dict(event, event_id=str(uuid.uuid4()), event_type='owner.message',
                     payload={'message': 'REPLY_PROBE merhaba'})
        assert inject(reply)['result'] == 'recorded'
        assert wait_state(reply['event_id'], 'delivered')['attempts'] == 1
        time.sleep(1)
        new = set(output.iterdir()) - before
        assert len(new) == 1
        slip = (next(iter(new)) / 'print.txt').read_text().replace('\n', '')
        # ADR 015: owner replies go through the tool loop (structured output);
        # the fake connector's example answer has empty text, so the
        # deterministic reply prints.
        assert 'Mesajın: REPLY_PROBE merhaba' in slip and 'Mesajını aldım' in slip, slip
        usage = ctl_lines('provider', 'usage')
        assert [u['calls'] for u in usage if u['action'] == 'provider_usage'] == [1]
        assert usage[0]['connector'] == 'fake' and usage[0]['outcomes'] == {'ok': 1}
        assert usage[-1]['action'] == 'provider_usage_total' and usage[-1]['calls'] == 1
        chain = ctl('explain', reply['event_id'])
        assert chain['behaviour'] == 'owner_reply' and chain['provider_calls'][0]['outcome'] == 'ok'
        assert [e['kind'] for e in chain['episodes']] == ['spoken']
        assert 'composed' in [a['action'] for a in chain['audit']]
        assert ctl_lines('memory', '--kind', 'spoken', '3')
        logs = dc('logs', '--no-color', capture_output=True).stdout
        assert '"action":"compose"' in logs
        assert 'REPLY_PROBE' not in json.dumps(evidence) + logs
        # M2-01/M2-02: strict policy with quiet hours around the current UTC time.
        now = time.gmtime()
        minute = now.tm_hour * 60 + now.tm_min
        hm = lambda m: f'{(m // 60) % 24:02d}:{m % 60:02d}'
        midnight = int(time.time()) - (now.tm_hour * 3600 + now.tm_min * 60 + now.tm_sec)
        with sqlite3.connect(state / 'neith.db') as db:
            spoken = db.execute('select count(*) from fingerprints where autonomous=1 and spoken_at>=?',
                                (midnight,)).fetchone()[0]
        db.close()
        (conf / 'neith.toml').write_text(
            f'[schedule]\ntimezone = "UTC"\nquiet_start = "{hm(minute - 60)}"\n'
            f'quiet_end = "{hm(minute + 120)}"\n[budget]\nautonomous_per_day = {spoken + 1}\n'
            '[novelty]\nwindow_hours = 24\n[behaviours]\ndaily_summary = false\n')
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        assert ctl('status')['schedule']['quiet_now'] is True
        before = set(output.iterdir())
        quiet = dict(event, event_id=str(uuid.uuid4()), payload={'message': 'QUIET_SENTINEL'})
        inject(quiet)
        assert wait_state(quiet['event_id'], 'suppressed')['decision'] == 'quiet_hours'
        urgent = dict(event, event_id=str(uuid.uuid4()), urgency='urgent', payload={'message': 'URGENT_SENTINEL'})
        inject(urgent)
        assert wait_state(urgent['event_id'], 'delivered')['decision'] == 'eligible_public_observation'
        repeat = dict(urgent, event_id=str(uuid.uuid4()), payload={'message': '  urgent_sentinel '})
        inject(repeat)
        assert wait_state(repeat['event_id'], 'suppressed')['decision'] == 'repeated_within_window'
        over = dict(urgent, event_id=str(uuid.uuid4()), payload={'message': 'OVER_BUDGET_SENTINEL'})
        inject(over)
        assert wait_state(over['event_id'], 'suppressed')['decision'] == 'communication_budget'
        owner = dict(event, event_id=str(uuid.uuid4()), event_type='owner.message',
                     payload={'message': 'OWNER_SENTINEL'})
        inject(owner)
        row = wait_state(owner['event_id'], 'pending')
        assert row['decision'] == 'deferred_quiet_hours' and row['waiting'] == 'quiet_hours'
        assert row['next_attempt_at'] == midnight + ((minute + 120) % 1440) * 60 + (86400 if minute + 120 >= 1440 else 0)
        time.sleep(1)
        assert len(set(output.iterdir()) - before) == 1
        chain = ctl('explain', urgent['event_id'])
        assert [c['name'] for c in chain['policy'][0]['checks']] == [
            'event_type', 'urgency', 'quiet_hours', 'novelty', 'communication_budget', 'route']
        assert chain['state'] == 'delivered' and chain['attempts'][0]['result'] == 'delivered'
        assert ctl('explain', owner['event_id'])['policy'][0]['verdict'] == 'defer'
        assert ctl('explain', over['event_id'])['policy'][0]['checks'][-1]['passed'] is False
        leaked = json.dumps(evidence) + dc('logs', '--no-color', capture_output=True).stdout
        assert 'SENTINEL' not in leaked
        # M2-08: the accelerated week inside the container, beside the live worker.
        # It uses its own throwaway database under TMPDIR, never NEITH_DB.
        with sqlite3.connect(state / 'neith.db') as db:
            rows_before = db.execute(f'select count(*) from events where {NOT_HEARTBEAT}').fetchone()[0]
        db.close()
        before = set(output.iterdir())
        started = time.monotonic()
        sim = dc('exec', '-T', '-e', 'TMPDIR=/state', 'neith', 'machinectl', 'simulate', 'week',
                 'scenarios/week_basic.yaml', '--report', '/state/week-report.json', capture_output=True)
        elapsed = time.monotonic() - started
        summary = json.loads(sim.stdout.strip().splitlines()[-1])
        report = json.loads((state / 'week-report.json').read_text())
        assert report == summary
        assert report['criteria'] == {'daily_limit': True, 'no_spam': True, 'quiet_hours': True, 'traceable': True}, report['failures']
        assert report['passed'] is True and report['failures'] == [] and report['days'] == 7
        assert all(sum(d['autonomous_delivered'].values()) <= 3 for d in report['per_day'])
        for key in ('repeated_within_window', 'quiet_hours', 'communication_budget', 'deferred_quiet_hours',
                    'delivered_urgent_in_quiet_hours', 'delivered_after_deferral', 'delivered_fallback_text'):
            assert report['exercised'][key] >= 1, key
        assert elapsed < 60, elapsed
        assert 'musluğu' not in sim.stdout and 'toplantı' not in sim.stdout
        evidence.append(json.dumps({'simulate_week': {k: report[k] for k in ('criteria', 'exercised', 'delivered', 'injected')},
                                    'seconds': round(elapsed, 1)}))
        assert not list(state.glob('neith-simulation-*'))
        assert set(output.iterdir()) == before
        with sqlite3.connect(state / 'neith.db') as db:
            assert db.execute(f'select count(*) from events where {NOT_HEARTBEAT}').fetchone()[0] == rows_before
        db.close()
        # M4/M5: the call channel against a fake telephony daemon on the host
        # (no Asterisk, no phone). Quiet hours are still active from the block above.
        telephony = FakeTelephony(run_dir)
        (conf / 'instruments.toml').write_text(CALL_INSTRUMENTS)
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        assert ctl('status')['schedule']['quiet_now'] is True
        probe = ctl('probe', 'lab-1')
        assert probe['ready'] is True and probe['transport'] == 'telephony' and probe['detail']['registered'] is True
        lab = [i for i in ctl('status')['instruments'] if i['id'] == 'lab-1'][0]
        assert lab['physical'] is True and lab['delivery_enabled'] is False
        assert lab['budget']['per_hour'] == 3 and lab['budget']['per_day'] == 10
        assert ctl('delivery', 'enable', 'lab-1')['delivery_enabled'] is True
        before = set(output.iterdir())
        quiet_call = ctl_lines('call', 'lab-1', 'CALL_SENTINEL sessiz')
        assert quiet_call[0]['decision'] == 'quiet_hours_call' and quiet_call[0]['state'] == 'suppressed'
        answered = ctl_lines('call', 'lab-1', 'CALL_SENTINEL merhaba', '--urgent', '--wait', '30')
        assert answered[0]['decision'] == 'eligible_owner_call'
        result = answered[1]
        assert result['action'] == 'call_result' and result['state'] == 'delivered', result
        assert result['ack'] == 'answered' and result['attempts'] == 1 and result['call']['talk_ms'] == 3000
        unanswered = ctl_lines('call', 'lab-1', 'CALL_SENTINEL NOANSWER', '--urgent', '--wait', '40')
        result = unanswered[1]
        assert result['state'] == 'failed' and result['attempts'] == 2 and result['last_error'] == 'call_no_answer', result
        voicemail = ctl('explain', result['voicemail_event'])
        assert voicemail['event']['event_type'] == 'telephone.unanswered'
        assert voicemail['event']['thread_id'] == result['event_id']
        assert voicemail['state'] == 'suppressed' and voicemail['decision'] == 'telephone_unanswered'
        assert [e['kind'] for e in voicemail['episodes']] == ['suppressed'] and voicemail['attempts'] == []
        assert 'telephone_unanswered' in [a['action'] for a in ctl('explain', result['event_id'])['audit']]
        calls = [r for r in telephony.requests if 'op' not in r]
        assert len(calls) == 3 and all(r['endpoint'] == 'lab-1' and r['caller_id'] == 'NEITH' for r in calls)
        assert calls[0]['delivery_id'] == answered[1]['event_id'] and calls[0]['ring_timeout_s'] == 5
        lab = [i for i in ctl('status')['instruments'] if i['id'] == 'lab-1'][0]
        assert lab['budget']['used_hour'] == 1
        assert set(output.iterdir()) == before
        logs = dc('logs', '--no-color', capture_output=True).stdout
        assert '"action":"telephone_unanswered"' in logs
        assert 'CALL_SENTINEL' not in json.dumps(evidence) + logs
        # Phone batch 2 (ADR 014): the owner leaves two messages on the fake
        # telephony inbox; the fake STT service transcribes them; the `fake`
        # model connector disposes; one printer with both print classes prints
        # the reply. Key 0 only remembers. Nothing logged carries the words.
        stt = FakeStt(run_dir, recordings)
        said = time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())
        month = recordings / said[:7]
        month.mkdir(exist_ok=True)
        for rid, keys in (('acc-rec-9', '9'), ('acc-rec-0', '0#')):
            meta = {'id': rid, 'endpoint': 'lab-1', 'started_at': said, 'ended_at': said, 'duration_ms': 9000,
                    'keys': keys, 'hangup_by': 'caller', 'audio_sha256': '0' * 64}
            (month / f'{rid}.wav').write_bytes(b'RIFF....WAVEfake')
            (month / f'{rid}.json').write_text(json.dumps(meta))
            telephony.items.append(meta)
        (conf / 'instruments.toml').write_text(PHONE_INSTRUMENTS)
        (conf / 'neith.toml').write_text(PHONE_CONFIG)
        dc('down', capture_output=True)
        dc('up', '-d', '--wait', capture_output=True)
        deadline = time.monotonic() + 30
        while True:
            recs = {r['id']: r for r in ctl_lines('recordings')}
            if len(recs) == 2 and all(r['event_id'] for r in recs.values()):
                replied = recs['acc-rec-9']['event_id']
                if wait_state(replied, 'delivered'):
                    break
            assert time.monotonic() < deadline, recs
            time.sleep(.5)
        assert telephony.acked == {'acc-rec-9', 'acc-rec-0'}
        assert sorted(r['path'] for r in stt.requests) == sorted(f'{said[:7]}/{rid}.wav' for rid in ('acc-rec-0', 'acc-rec-9'))
        assert all(r['stt'] == 'done' and r['stt_engine'] == 'fake-stt' and r['audio'] for r in recs.values())
        remembered = wait_state(recs['acc-rec-0']['event_id'], 'suppressed')
        assert remembered['decision'] == 'remember_only'
        chain = ctl('explain', replied)
        assert chain['event']['source'] == 'phone' and chain['event']['privacy'] == 'private'
        assert chain['instrument'] == 'simulated-printer-1' and chain['decision'] == 'phone_reply_scheduled'
        assert chain['recording']['keys'] == '9'
        assert [p['stage'] for p in chain['policy']] == ['intake', 'disposition']
        assert {'phone_message', 'disposition', 'dice'} <= {a['action'] for a in chain['audit']}
        assert chain['provider_calls'][0]['behaviour'] == 'phone_disposition'
        assert ctl('explain', recs['acc-rec-0']['event_id'])['provider_calls'] == []
        slips = [p.read_text() for p in output.glob('*/print.txt') if 'KAYIT' in p.read_text()]
        assert len(slips) == 1 and f'KAYIT {said[11:16]}' in slips[0], slips
        status = ctl('status')
        printer = [i for i in status['instruments'] if i['id'] == 'simulated-printer-1'][0]
        assert printer['channel_classes'] == ['print_public', 'print_private'] and printer['role'] == 'the only printer'
        assert status['schedule']['telephony']['atmosphere'] == 'old-line'
        deleted = ctl('recordings', 'delete', 'acc-rec-9')
        assert deleted == {'action': 'recording_delete', 'recording': 'acc-rec-9', 'deleted': True}
        assert not (month / 'acc-rec-9.wav').exists() and not (month / 'acc-rec-9.json').exists()
        assert (month / 'acc-rec-0.wav').exists()
        logs = dc('logs', '--no-color', capture_output=True).stdout
        assert '"action":"inbox"' in logs and '"action":"disposition"' in logs and '"action":"transcribe"' in logs
        with sqlite3.connect(state / 'neith.db') as db:
            assert db.execute("select transcript from recordings where id='acc-rec-9'").fetchone()[0] == '[redacted]'
            assert 'PHONE_SENTINEL' in db.execute("select transcript from recordings where id='acc-rec-0'").fetchone()[0]
        db.close()
        assert 'PHONE_SENTINEL' not in json.dumps(evidence) + logs + ''.join(slips)
        # Capabilities batch 1, agent K (ADR 015): the model's tools against
        # fake search and media services on the host sockets; the phone
        # disposition above already ran through the tool loop (fake connector:
        # final at once). Every call is a `tool_call` audit row without text.
        search = FakeService(run_dir, 'search.sock', fake_search)
        media = FakeService(run_dir, 'media.sock', fake_media)
        try:
            disposition = [a for a in ctl('explain', replied)['audit'] if a['action'] == 'disposition'][0]
            assert json.loads(disposition['detail'])['model']['tools']['rounds'] == 0
            tools = ctl('tools')
            assert tools['enabled'] is True and tools['max_rounds'] == 4 and len(tools['owner']) == 10
            assert 'memory_search' not in tools['behaviour']
            found = ctl('tools', 'call', 'web_search', json.dumps({'q': 'TOOL_SENTINEL hava', 'n': 3}))
            assert found['outcome'] == 'ok' and len(found['result']['results']) == 3, found
            assert search.requests[0] == {'op': 'search', 'q': 'TOOL_SENTINEL hava', 'n': 3, 'lang': 'tr'}
            page = ctl('tools', 'call', 'fetch_page', json.dumps({'url': 'https://example.org/a'}))
            assert page['outcome'] == 'ok' and len(page['result']['text']) <= 3500
            assert ctl('tools', 'call', 'fetch_page', json.dumps({'url': 'file:///etc/passwd'}))['outcome'] == 'invalid_url'
            clip = ctl('tools', 'call', 'play_clip', json.dumps({'query': 'TOOL_SENTINEL kuzu'}))
            assert clip['outcome'] == 'ok' and clip['result']['clip_id'] == 'acc-clip-1'
            assert media.requests[0]['op'] == 'clip' and media.requests[0]['start'] == 'auto'
            at = time.strftime('%Y-%m-%dT%H:%M', time.gmtime(time.time() + 86400))
            reminder = ctl('tools', 'call', 'create_reminder', json.dumps({'title': 'TOOL_SENTINEL dişçi', 'at': at}))
            assert reminder['outcome'] == 'ok', reminder
            listed = ctl('tools', 'call', 'list_jobs', '{}')['result']['jobs']
            assert [j['id'] for j in listed] == [reminder['result']['job_id']]
            assert ctl('tools', 'call', 'cancel_job', json.dumps({'id': listed[0]['id']}))['result']['cancelled'] is True
            assert ctl('tools', 'call', 'remember', json.dumps({'fact': 'TOOL_SENTINEL kırmızı şemsiye'}))['outcome'] == 'ok'
            recalled = ctl('tools', 'call', 'memory_search', json.dumps({'query': 'şemsiye', 'kind': 'facts'}))
            assert len(recalled['result']['memories']) == 1
            assert ctl('tools', 'call', 'weather', json.dumps({'when': 'now'}))['outcome'] == 'weather_unavailable'
            search.close()
            assert ctl('tools', 'call', 'web_search', json.dumps({'q': 'x'}))['outcome'] == 'search_unavailable'
            audit_rows = [a for a in ctl_lines('audit', '100') if a['action'] == 'tool_call']
            assert len(audit_rows) == 11 and all(json.loads(a['detail'])['args_sha256'] for a in audit_rows)
            logs = dc('logs', '--no-color', capture_output=True).stdout
            private = json.dumps(audit_rows) + json.dumps(ctl('status')) + json.dumps(ctl_lines('memory', '100')) + logs
            assert 'TOOL_SENTINEL' not in private and 'TOOL_RESULT' not in private
        finally:
            search.close()
            media.close()
        print(f'Acceptance pass {number}: tools PASS (tool loop on the phone disposition, tools list, web_search/fetch_page via fake search socket, SSRF scheme guard, play_clip via fake media socket, reminder create/list/cancel, remember/memory_search, weather tool, dead service code, tool_call audit without text)')
        # Capabilities batch 1, R (ADR 016): an owner reminder added with
        # `machinectl jobs add` fires seconds later as a `job.fire` event, is
        # worded by the fake connector and printed once; a recurring job is
        # cancelled before it fires. `jobs` output (titles) is kept out of the
        # evidence; logs, status, audit and explain never carry titles or notes.
        def jobs_cli(*args):
            result = dc('exec', '-T', 'neith', 'machinectl', 'jobs', *args, capture_output=True)
            return [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
        before = set(output.iterdir())
        due = time.strftime('%Y-%m-%dT%H:%M:%S', time.gmtime(time.time() + 5))
        added = jobs_cli('add', json.dumps({'title': 'JOB_SENTINEL çöpü çıkar', 'at': due,
                                            'note': 'JOB_NOTE_SENTINEL', 'channel_hint': 'print'}))[0]
        assert added['action'] == 'job_add' and added['kind'] == 'reminder'
        later = jobs_cli('add', json.dumps({'title': 'JOB_SENTINEL sabah', 'cron': '0 9 * * *', 'lead': ['PT1H']}))[0]
        assert later['kind'] == 'recurring'
        listed = {j['job_id']: j for j in jobs_cli('list')}
        assert {added['job_id'], later['job_id']} <= set(listed)
        assert listed[added['job_id']]['has_note'] is True and 'JOB_NOTE_SENTINEL' not in json.dumps(listed)
        assert jobs_cli('cancel', later['job_id'])[0]['cancelled'] is True
        deadline = time.monotonic() + 40
        while True:
            fired = {j['job_id']: j for j in jobs_cli('list', 'all')}[added['job_id']]
            if fired['state'] == 'done' and fired['event_id']:
                break
            assert time.monotonic() < deadline, fired['state']
            time.sleep(.5)
        assert fired['fired'] == 1
        row = wait_state(fired['event_id'], 'delivered')
        assert row['behaviour'] == 'job_fire' and row['attempts'] == 1
        assert later['job_id'] in {j['job_id'] for j in jobs_cli('list', 'cancelled')}
        chain = ctl('explain', fired['event_id'])
        assert chain['event']['event_type'] == 'job.fire' and chain['event']['thread_id'] == added['job_id']
        assert chain['event']['privacy'] == 'private' and chain['instrument'] == 'simulated-printer-1'
        assert chain['job']['state'] == 'done' and chain['provider_calls'][0]['behaviour'] == 'job_fire'
        assert chain['policy'][0]['checks'][3]['detail'] == 'owner_bypass'
        assert {'behaviour_trigger', 'composed'} <= {a['action'] for a in chain['audit']}
        new = set(output.iterdir()) - before
        assert len(new) == 1
        slip = (next(iter(new)) / 'print.txt').read_text().replace('\n', '')
        assert 'JOB_SENTINEL' in slip, slip  # worded through the tool loop; fake -> deterministic fallback
        audit = ctl_lines('audit', '200')
        assert {'job_created', 'job_cancelled'} <= {a['action'] for a in audit}
        logs = dc('logs', '--no-color', capture_output=True).stdout
        assert '"action":"job"' in logs and '"outcome":"fired"' in logs
        assert 'JOB_SENTINEL' not in json.dumps(evidence) + logs + json.dumps(ctl('status'))
        assert 'JOB_NOTE_SENTINEL' not in json.dumps(evidence) + logs
        print(f'Acceptance pass {number}: PASS (kill/recreate, queue, memory, pause, print, suppression, failure, retry, dedupe, dead letter, replay, delivery gate, audit, schema 7, owner reply via fake provider, provider usage, episodes, quiet hours, urgent, novelty, communication budget, deferral, explain, simulated week: 4 exit criteria, call probe, quiet-hours call, answered call, unanswered call -> retry -> voicemail event, phone inbox -> STT -> disposition -> reply slip, key 0 remembers, recordings delete, schema 7 jobs: add -> job.fire -> slip, cancel, list)')
    finally:
        output.chmod(0o700)
        if telephony:
            telephony.close()
        if stt:
            stt.close()
        (root / 'transcript.json').write_text(json.dumps(evidence, indent=2))
        dc('down', capture_output=True)
        print(f'Evidence: {root.relative_to(ROOT)}')

if __name__ == '__main__':
    if os.getuid() == 0:
        raise SystemExit('Run as a non-root user so the permission-failure drill is meaningful.')
    run(['docker', 'build', '-t', IMAGE, '.'], timeout=600)
    scenario(1)
    scenario(2)
