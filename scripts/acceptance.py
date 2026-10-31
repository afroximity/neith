#!/usr/bin/env python3
"""Isolated M0/M1-05/M1-06 acceptance, repeated twice. Keeps evidence under var/acceptance-* ."""
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import time
import uuid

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
    config = root / 'compose.json'
    config.write_text(json.dumps({'services': {'neith': {
        'image': IMAGE,
        'user': f'{os.getuid()}:{os.getgid()}',
        'environment': {'NEITH_DB': '/state/neith.db', 'NEITH_OUTPUT': '/output', 'NEITH_PROVIDER': 'disabled'},
        'volumes': [f'{state}:/state', f'{output}:/output'],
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
        assert '"schema_version":3' in started and '"dead_letter":1' in started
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
            assert db.execute('select count(*) from events').fetchone()[0] == 4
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
            assert db.execute('select count(*) from events').fetchone()[0] == 6
            assert db.execute('select count(*) from attempts').fetchone()[0] == 8
            assert db.execute('select count(*) from memory').fetchone()[0] == 6
            assert db.execute('select count(*) from audit').fetchone()[0] == 10
            assert db.execute('pragma user_version').fetchone()[0] == 3
        db.close()
        assert len(list(output.glob('*/print.txt'))) == 6
        assert 'PRIVATE_SENTINEL' not in dc('logs', '--no-color', capture_output=True).stdout
        print(f'Acceptance pass {number}: PASS (kill/recreate, queue, memory, pause, print, suppression, failure, retry, dedupe, dead letter, replay, delivery gate, audit)')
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
