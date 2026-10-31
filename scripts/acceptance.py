#!/usr/bin/env python3
"""Isolated M0/M1-05/M1-06/M2-01/M2-02/M2-03..08 acceptance, repeated twice. Keeps evidence under var/acceptance-* ."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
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
    (conf / 'neith.toml').write_text(RELAXED)
    config = root / 'compose.json'
    config.write_text(json.dumps({'services': {'neith': {
        'image': IMAGE,
        'user': f'{os.getuid()}:{os.getgid()}',
        'environment': {'NEITH_DB': '/state/neith.db', 'NEITH_OUTPUT': '/output', 'NEITH_PROVIDER': 'fake',
                        'NEITH_CONFIG': '/config/neith.toml'},
        'volumes': [f'{state}:/state', f'{output}:/output', f'{conf}:/config:ro'],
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
        assert '"schema_version":5' in started and '"provider":"fake"' in started and '"runtime_config":"file"' in started and '"dead_letter":1' in started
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
            assert db.execute('pragma user_version').fetchone()[0] == 5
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
        assert 'Mesajın: REPLY_PROBE merhaba' in slip and 'owner_reply:' in slip, slip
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
        print(f'Acceptance pass {number}: PASS (kill/recreate, queue, memory, pause, print, suppression, failure, retry, dedupe, dead letter, replay, delivery gate, audit, schema 5, owner reply via fake provider, provider usage, episodes, quiet hours, urgent, novelty, communication budget, deferral, explain, simulated week: 4 exit criteria)')
    finally:
        output.chmod(0o700)
        (root / 'transcript.json').write_text(json.dumps(evidence, indent=2))
        dc('down', capture_output=True)
        print(f'Evidence: {root.relative_to(ROOT)}')

if __name__ == '__main__':
    if os.getuid() == 0:
        raise SystemExit('Run as a non-root user so the permission-failure drill is meaningful.')
    run(['docker', 'build', '-t', IMAGE, '.'], timeout=600)
    scenario(1)
    scenario(2)
