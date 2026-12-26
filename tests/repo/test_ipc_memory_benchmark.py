"""Fail-closed contracts for the subprocess benchmark's acceptance records."""
from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

ROOT = Path(__file__).resolve().parents[2]
HARNESS = ROOT / 'tools' / 'benchmarks' / 'ipc_memory.py'


@pytest.fixture
def harness():
    name = '_ipc_memory_benchmark_contract_test'
    spec = importlib.util.spec_from_file_location(name, HARNESS)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    try:
        yield module
    finally:
        sys.modules.pop(name, None)


@pytest.mark.parametrize('key,value', [
    ('response_only', 'false'),
    ('memory_stats', 'false'),
    ('require_memory_stats', 1),
    ('allow_unavailable_stats_after_shutdown', 'false'),
    ('expect_error_substring', ''),
    ('expect_error_substring', 1),
    ('child_timeout', '1'),
    ('child_timeout', True),
    ('child_timeout', float('inf')),
    ('python', None),
])
def test_invalid_row_spec_fails_before_any_spawn(harness, monkeypatch, key, value):
    row = dict(harness.matrix_rows()[0], python=sys.executable)
    row[key] = value
    monkeypatch.setattr(sys, 'argv', [str(HARNESS), '--row-spec', json.dumps(row)])

    def unexpected_spawn(*args, **kwargs):
        pytest.fail('invalid row spec reached process creation')

    monkeypatch.setattr(harness.subprocess, 'Popen', unexpected_spawn)
    with pytest.raises(SystemExit) as exc:
        harness.main()
    assert exc.value.code == 2


@pytest.mark.parametrize('case,returncode,expected_exit', [
    ('valid', 0, 0),
    ('valid', 1, 1),
    ('nonobject', 0, 1),
    ('server_hash_mismatch', 0, 1),
])
@pytest.mark.parametrize('use_job', [False, True])
def test_matrix_requires_successful_process_and_complete_identity(
    harness, monkeypatch, tmp_path, case, returncode, expected_exit, use_job,
):
    identity = {'native_path': 'fixture-native.so', 'native_sha256': 'a' * 64}
    record = {
        'ok': True, 'failures': [],
        'benchmark': {'workers': [dict(identity)], 'server': dict(identity)},
    }
    if case == 'nonobject':
        record = []
    elif case == 'server_hash_mismatch':
        record['benchmark']['server']['native_sha256'] = 'b' * 64

    class CompletedRow:
        pid = 999999  # No actual process is created by this fixture.

        def __init__(self, *args, **kwargs):
            assert kwargs['start_new_session'] is (not use_job)
            assert kwargs['creationflags'] == (4 if use_job else 0)
            self.returncode = returncode

        def communicate(self, timeout=None):
            return json.dumps(record), ''

        def poll(self):
            return self.returncode

        def kill(self):
            pytest.fail('a completed row must not be signalled')

    job_events = []
    job = SimpleNamespace(
        assign_and_resume=lambda proc: job_events.append(('assigned', proc)),
        alive=lambda: False,
        close=lambda: job_events.append(('closed', None)),
    )
    monkeypatch.setattr(harness, 'row_job', lambda: job if use_job else None)
    monkeypatch.setattr(harness.subprocess, 'Popen', CompletedRow)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    args = SimpleNamespace(
        output_dir=tmp_path, only='idle_small_rpc_roomy_memory', python=sys.executable,
        require_complete=False,
        memory_stats=False, require_memory_stats=False,
        allow_unavailable_stats_after_shutdown=False, child_timeout=2, row_timeout=2,
    )
    assert harness.run_matrix(args) == expected_exit
    result = json.loads((tmp_path / 'matrix.json').read_text())
    assert result['complete'] is False
    assert result['rows'][0]['exit_code'] == returncode
    if use_job:
        assert len(job_events) == 2
        assert job_events[0][0] == 'assigned'
        assert isinstance(job_events[0][1], CompletedRow)
        assert job_events[1] == ('closed', None)
    if returncode != 0:
        assert result['totals']['passed'] == 0
        assert result['totals']['failed'] == 1
    if case == 'server_hash_mismatch':
        assert result['native']['agreement'] is False


def test_barrier_waits_for_every_ready_worker(harness, tmp_path):
    import threading
    import time
    from types import SimpleNamespace
    from ipc_evidence import SampleLog

    coord = tmp_path / 'coord'
    coord.mkdir()
    controller = SampleLog(tmp_path, {'role': 'controller', 'pid': 100, 'worker_index': -1}, {}, {})
    logs = [SampleLog(tmp_path, {'role': 'normal', 'pid': 100, 'worker_index': i}, {}, {}) for i in range(2)]
    children = [SimpleNamespace(poll=lambda: None) for _ in logs]
    observed = []
    waiter = threading.Thread(target=lambda: observed.append(harness.release_workers(coord, children, 2, controller)))
    waiter.start()
    first = threading.Thread(target=lambda: harness.wait_for_release(coord, 0, 2, logs[0]))
    first.start()
    while not (coord / 'ready-0.json').exists():
        time.sleep(0.001)
    assert not (coord / 'release.json').exists()
    second = threading.Thread(target=lambda: harness.wait_for_release(coord, 1, 2, logs[1]))
    second.start()
    for thread in (first, second, waiter):
        thread.join(3)
        assert not thread.is_alive()
    release = json.loads((coord / 'release.json').read_text())
    assert release == observed[0]
    assert all(json.loads((coord / f'ready-{i}.json').read_text())['ready_ns'] <= release['release_ns'] for i in range(2))
    controller.close()
    for log in logs:
        log.close()


def test_failed_worker_prevents_barrier_release(harness, tmp_path):
    from ipc_evidence import SampleLog
    with SampleLog(tmp_path, {'role': 'controller', 'pid': 100, 'worker_index': -1}, {}, {}) as log:
        with pytest.raises(RuntimeError, match='before the ready barrier'):
            harness.release_workers(tmp_path, [SimpleNamespace(poll=lambda: 1)], 1, log)
    assert not (tmp_path / 'release.json').exists()


def test_failed_and_timed_out_calls_are_persisted(harness, tmp_path):
    from ipc_evidence import SampleLog, summarize_samples
    with SampleLog(tmp_path, {'role': 'normal', 'pid': 100, 'worker_index': 0}, {}, {}) as log:
        def timeout(_):
            raise TimeoutError('deadline')
        def error(_):
            raise RuntimeError('failure')
        for index, call in enumerate((lambda value: value, error, timeout, lambda _: b'wrong')):
            harness.call_sample(log, index, call, b'expected')
        summary = summarize_samples(log.samples)
        assert (summary['attempts'], summary['successes'], summary['failures'], summary['timeouts']) == (4, 1, 2, 1)
        assert summary['failure_rate'] == 0.75
        assert [sample['request_id'] for sample in log.samples] == list(range(4))
        assert log.samples[-1]['integrity_ok'] is False
        assert len(log.samples_path.read_text().splitlines()) == 5


def test_memory_stats_use_only_common_current_fields(harness):
    scope = dict(domain_id=1, generation=1, frozen=True, closed=False,
                 memory=None, file_spill=None, abandoned_releases=7)
    holds = {key: 0 for key in ('active_holds', 'total_held_bytes', 'oldest_hold_seconds', 'by_direction')}
    holds['historical_field'] = 99
    stats = harness.common_memory_stats({'client': scope, 'server': scope, 'retired': [dict(scope, role='server')], 'holds': holds})
    assert set(stats['holds']) == {'active_holds', 'total_held_bytes', 'oldest_hold_seconds', 'by_direction'}
    assert 'abandoned_releases' not in stats['server']
    assert 'abandoned_releases' not in stats['retired'][0]


def test_windows_row_is_assigned_before_resume_and_job_is_closed(harness, monkeypatch, tmp_path):
    trace = []
    native = {'native_path': '/fixture/native', 'native_sha256': 'a' * 64}
    row = {'ok': True, 'failures': [], 'benchmark': {'workers': [native], 'server': native}}
    class Child:
        pid = 424242
        returncode = 0
        def __init__(self, command, **kwargs):
            assert kwargs['creationflags'] == 4
            assert kwargs['start_new_session'] is False
            trace.append('spawn_suspended')
        def communicate(self, timeout=None):
            trace.append('communicate')
            return json.dumps(row), ''
    job = SimpleNamespace(assign_and_resume=lambda proc: trace.append('assign_resume'),
                          alive=lambda: False, close=lambda: trace.append('job_closed'))
    monkeypatch.setattr(harness, 'row_job', lambda: job)
    monkeypatch.setattr(harness.subprocess, 'Popen', Child)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    args = SimpleNamespace(output_dir=tmp_path, only='idle_small_rpc_roomy_memory',
        require_complete=False,
        python=sys.executable, memory_stats=False, require_memory_stats=False,
        allow_unavailable_stats_after_shutdown=False, child_timeout=2, row_timeout=2)
    assert harness.run_matrix(args) == 0
    assert trace == ['spawn_suspended', 'assign_resume', 'communicate', 'job_closed']


@pytest.mark.parametrize('extra', [['--only', 'idle_'], ['--list-rows']])
def test_require_complete_rejects_non_full_modes_before_running(harness, monkeypatch, tmp_path, capsys, extra):
    monkeypatch.setattr(sys, 'argv', [str(HARNESS), '--mode', 'matrix', '--require-complete',
                                   *extra, '--output-dir', str(tmp_path)])
    monkeypatch.setattr(harness, 'run_matrix', lambda args: pytest.fail('non-full mode reached matrix execution'))
    monkeypatch.setattr(harness, 'list_rows', lambda: pytest.fail('list_rows ran with --require-complete'))
    with pytest.raises(SystemExit) as exc:
        harness.main()
    assert exc.value.code == 2
    assert '--require-complete cannot be combined' in capsys.readouterr().err


@pytest.mark.parametrize('case', ['valid', 'native_disagreement', 'row_failed', 'missing_provenance'])
def test_require_complete_uses_all_rows_and_native_agreement(harness, monkeypatch, tmp_path, case):
    table = harness.matrix_rows()

    def launch(command, **kwargs):
        spec = json.loads(command[-1])
        last = spec['name'] == table[-1]['name']
        digest = 'b' if last and case == 'native_disagreement' else 'a'
        identity = {'native_path': 'fixture-native', 'native_sha256': digest * 64}
        workers = [] if last and case == 'missing_provenance' else [identity] * spec['workers']
        ok = not (last and case == 'row_failed')
        row = {'ok': ok, 'failures': [],
               'benchmark': {'workers': workers, 'server': identity}}
        return SimpleNamespace(returncode=int(not ok), communicate=lambda timeout: (json.dumps(row), ''))

    monkeypatch.setattr(harness, 'row_job', lambda: None)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    monkeypatch.setattr(harness.subprocess, 'Popen', launch)
    monkeypatch.setattr(sys, 'argv', [str(HARNESS), '--mode', 'matrix', '--require-complete',
                                   '--output-dir', str(tmp_path)])
    with pytest.raises(SystemExit) as exc:
        harness.main()
    assert exc.value.code == int(case != 'valid')
    result = json.loads((tmp_path / 'matrix.json').read_text())
    assert result['complete'] is True
    assert [row['name'] for row in result['rows']] == [row['name'] for row in table]
    assert result['native']['agreement'] is (case in {'valid', 'row_failed'})
    assert bool(result['failures']) is (case == 'missing_provenance')
    assert result['totals']['failed'] == int(case == 'row_failed')


@pytest.mark.parametrize('timed_out', [False, True])
def test_windows_row_reports_residual_processes_before_terminating_job(harness, monkeypatch, tmp_path, timed_out):
    trace = []
    residual = [{'pid': 42, 'image': 'compiler-helper.exe'}, {'pid': 43, 'query_error': 5}]
    identity = {'native_path': 'fixture-native', 'native_sha256': 'a' * 64}
    row = {'ok': True, 'failures': [], 'benchmark': {'workers': [identity], 'server': identity}}

    def communicate(timeout):
        if timed_out:
            raise subprocess.TimeoutExpired('row-controller', timeout)
        return json.dumps(row), ''

    proc = SimpleNamespace(returncode=0, communicate=communicate)
    job = SimpleNamespace(
        assign_and_resume=lambda proc: None,
        alive=lambda: 'stop' not in trace,
        diagnostics=lambda: trace.append('diagnostics') or residual,
        stop=lambda: trace.append('stop'),
        close=lambda: trace.append('close'),
    )
    clock = [0.0]
    fake_time = SimpleNamespace(
        perf_counter=lambda: clock[0],
        sleep=lambda dt: clock.__setitem__(0, clock[0] + dt),
    )
    monkeypatch.setitem(harness.wait_until_empty.__globals__, 'time', fake_time)
    monkeypatch.setattr(harness, 'row_job', lambda: job)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    monkeypatch.setattr(harness.subprocess, 'Popen', lambda *args, **kwargs: proc)
    monkeypatch.setattr(harness, 'drain_killed_child', lambda proc: trace.append('drain'))
    name = 'idle_small_rpc_roomy_memory'
    args = SimpleNamespace(output_dir=tmp_path, only=name, python=sys.executable,
        require_complete=False, memory_stats=False, require_memory_stats=False,
        allow_unavailable_stats_after_shutdown=False, child_timeout=2, row_timeout=2)

    assert harness.run_matrix(args) == 1
    assert trace == (['diagnostics', 'stop', 'drain', 'close'] if timed_out
                     else ['diagnostics', 'stop', 'close'])
    result = json.loads((tmp_path / 'rows' / f'{name}.json').read_text())
    assert result['residual_processes'] == residual
    assert result['terminated_by_matrix'] is True
    assert result['exit_code'] == (1 if timed_out else 0)
    assert result['ok'] is False
    failures = json.dumps(result['failures'])
    assert 'compiler-helper.exe' in failures and 'query_error' in failures
    assert ('join timeout' in failures) is timed_out


def test_windows_row_allows_brief_job_teardown_settle_after_clean_exit(harness, monkeypatch, tmp_path):
    polls = iter([True, True, False])
    clock = [0.0]
    trace = []
    identity = {'native_path': 'fixture-native', 'native_sha256': 'a' * 64}
    row = {'ok': True, 'failures': [], 'benchmark': {'workers': [identity], 'server': identity}}
    proc = SimpleNamespace(returncode=0, communicate=lambda timeout: (json.dumps(row), ''))
    job = SimpleNamespace(
        assign_and_resume=lambda proc: trace.append('assign_resume'),
        alive=lambda: next(polls, False),
        diagnostics=lambda: pytest.fail('transient teardown should not query diagnostics'),
        stop=lambda: pytest.fail('transient teardown should not terminate job'),
        close=lambda: trace.append('close'),
    )
    fake_time = SimpleNamespace(
        perf_counter=lambda: clock[0],
        sleep=lambda dt: clock.__setitem__(0, clock[0] + dt),
    )
    monkeypatch.setitem(harness.wait_until_empty.__globals__, 'time', fake_time)
    monkeypatch.setattr(harness, 'row_job', lambda: job)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    monkeypatch.setattr(harness.subprocess, 'Popen', lambda *args, **kwargs: proc)
    name = 'idle_small_rpc_roomy_memory'
    args = SimpleNamespace(output_dir=tmp_path, only=name, python=sys.executable,
        require_complete=False, memory_stats=False, require_memory_stats=False,
        allow_unavailable_stats_after_shutdown=False, child_timeout=2, row_timeout=2)

    assert harness.run_matrix(args) == 0
    assert trace == ['assign_resume', 'close']
    assert clock[0] == pytest.approx(2 * harness.wait_until_empty.__globals__['POST_EXIT_SETTLE_POLL_S'])
    result = json.loads((tmp_path / 'rows' / f'{name}.json').read_text())
    assert result['ok'] is True
    assert result['terminated_by_matrix'] is False
    assert result['failures'] == []


def test_worker_records_every_call_and_only_readies_after_warmup(harness, monkeypatch, tmp_path):
    from types import ModuleType
    cc = ModuleType('c_two')
    cc._native = object()
    cc.crm = lambda **kwargs: lambda cls: cls
    state = {'calls': 0}
    class Proxy:
        def echo(self, payload):
            index = state['calls']
            state['calls'] += 1
            if index == 3:
                raise TimeoutError('call deadline')
            if index == 4:
                raise RuntimeError('resource error')
            return payload
    proxy = Proxy()
    cc.connect = lambda *args, **kwargs: proxy
    cc.with_call_options = lambda client, **kwargs: client
    cc.hold = lambda call: lambda payload: SimpleNamespace(value=call(payload), release=lambda: None)
    cc.close = lambda client: None
    cc.shutdown = lambda **kwargs: {'completed': True}
    monkeypatch.setitem(sys.modules, 'c_two', cc)
    monkeypatch.setattr(harness, 'configure', lambda cc, args: {})
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    monkeypatch.setattr(harness, 'runtime_provenance', lambda native: {
        'module_path': '/fixture/native', 'sha256': 'a' * 64, 'repo': {'head': 'fixture'},
    })
    inactive = dict(memory=None, file_spill=None)
    empty = {'client': inactive, 'server': inactive, 'retired': [], 'holds': {
        'active_holds': 0, 'total_held_bytes': 0, 'oldest_hold_seconds': 0, 'by_direction': {},
    }}
    monkeypatch.setattr(harness, 'snapshot_memory_stats', lambda: {'available': True, 'stats': empty})
    def ready(*args):
        assert state['calls'] == 2
        return {'release_ns': 1}
    monkeypatch.setattr(harness, 'wait_for_release', ready)
    args = harness.row_namespace(dict(harness.matrix_rows()[0], python=sys.executable,
        calls=3, warmup=2, output_dir=str(tmp_path), memory_stats=True))
    args.worker_index = 0
    args.coord_dir = tmp_path
    args.address = 'ipc://fixture'
    result = harness.measure(args)
    assert result['ok'] is False
    assert result['summary']['attempts'] == 3
    assert (result['summary']['successes'], result['summary']['failures'], result['summary']['timeouts']) == (1, 1, 1)
    assert len(result['failures']) == 2
    records = [json.loads(line) for line in Path(result['samples_path']).read_text().splitlines()]
    assert records[0]['provenance']['source_commit'] == 'fixture'
    assert len(records) == 7  # metadata + two warmups + three attempts + hold validation
    assert [record['status'] for record in records if record.get('measurement')] == ['success', 'timeout', 'error']


def test_numeric_public_deadline_error_is_a_timeout(harness, tmp_path):
    from ipc_evidence import SampleLog
    class CallDeadlineExceeded(Exception):
        code = 715  # IntEnum stringification on Python 3.11+ is numeric.
    def expire(_):
        raise CallDeadlineExceeded('call deadline exceeded')
    with SampleLog(tmp_path, {'role': 'normal', 'pid': 123, 'worker_index': 0}, {}, {}) as log:
        _, sample = harness.call_sample(log, 0, expire, b'x')
    assert sample['status'] == 'timeout'
    assert sample['error_type'] == 'CallDeadlineExceeded'


def test_worker_failure_before_barrier_keeps_original_report(harness, monkeypatch, tmp_path):
    failure = {'pid': 999, 'ok': False, 'failures': ['original native import failure'],
               'error_type': 'ImportError', 'traceback_tail': 'original traceback'}
    class Child:
        pid = 999
        returncode = 1
        def __init__(self, *args, **kwargs):
            pass
        def poll(self):
            return 1
        def communicate(self, timeout=None):
            return json.dumps(failure), 'native import stderr'
    monkeypatch.setattr(harness.subprocess, 'Popen', Child)
    monkeypatch.setattr(harness, 'source_commit', lambda: 'fixture')
    monkeypatch.setattr(harness.tempfile, 'mkdtemp', lambda **kwargs: str(tmp_path / 'ipc'))
    monkeypatch.setenv('C2_IPC_ROOT', 'fixture-original')
    args = harness.row_namespace(dict(harness.matrix_rows()[0], python=sys.executable,
        topology='pairs', output_dir=str(tmp_path)))
    result = harness.run_controller(args)
    assert result['ok'] is False
    assert result['workers'][0]['failures'] == ['original native import failure']
    assert json.loads((tmp_path / 'child-999.stdout.json').read_text()) == failure
    assert (tmp_path / 'child-999.stderr.log').read_text() == 'native import stderr'
    assert result['child_processes'][0]['exit_code'] == 1


def test_cleanup_budget_charge_cannot_pass(harness):
    inactive = dict(memory=None, file_spill=None)
    stats = {'client': inactive, 'server': inactive,
        'retired': [{'role': 'client', 'memory': None, 'file_spill': {'used_bytes': 4096}}],
        'holds': {'active_holds': 0}}
    failures = []
    harness.require_no_charges({'available': True, 'stats': stats}, 'cleanup', failures)
    assert failures and 'client/file_spill=4096' in failures[0]
