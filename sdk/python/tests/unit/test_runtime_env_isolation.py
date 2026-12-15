"""Per-Runtime environment isolation (`inherit_env=False`)."""
from __future__ import annotations

import os
from pathlib import Path

import pytest

import c_two as cc
from c_two._native import RuntimeSession


@cc.crm(namespace='test.env-isolation', version='0.1.0')
class Echo:
    def echo(self, value: str) -> str: ...


class EchoResource:
    def __init__(self, prefix: str = 'ok:'):
        self.prefix = prefix

    def echo(self, value: str) -> str:
        return self.prefix + value


@pytest.mark.parametrize('value', ['false', 'true', 0, 1, None])
def test_runtime_rejects_non_bool_inherit_env(value) -> None:
    with pytest.raises(TypeError, match='inherit_env must be a bool'):
        cc.Runtime(inherit_env=value)


def test_runtime_inherit_env_false_ignores_poisoned_env_and_survives_shutdown(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    poisoned_env_file = tmp_path / 'poisoned.env'
    poisoned_env_file.write_text(
        'C2_MEMORY_BUDGET_BYTES=not-a-number\n'
        'C2_MAX_PAYLOAD_SIZE=not-a-number\n'
        'C2_RELAY_ANCHOR_ADDRESS=http://127.0.0.1:1\n',
        encoding='utf-8',
    )
    (tmp_path / '.env').write_text(
        'C2_MEMORY_BUDGET_BYTES=still-invalid\n'
        'C2_RELAY_USE_PROXY=not-a-bool\n',
        encoding='utf-8',
    )
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv('C2_ENV_FILE', str(poisoned_env_file))
    monkeypatch.setenv('C2_RELAY_ANCHOR_ADDRESS', 'http://127.0.0.1:1')
    monkeypatch.setenv('C2_RELAY_USE_PROXY', 'not-a-bool')
    monkeypatch.setenv('C2_MEMORY_BUDGET_BYTES', 'not-a-number')
    monkeypatch.setenv('C2_FILE_SPILL_BUDGET_BYTES', 'not-a-number')
    monkeypatch.setenv('C2_MAX_PAYLOAD_SIZE', 'not-a-number')
    monkeypatch.setenv('C2_IPC_ROOT', 'relative-poisoned-ipc-root')

    custom_root = tmp_path / 'isolated-ipc'
    custom_root.mkdir()

    isolated = cc.Runtime(inherit_env=False)
    inherited = cc.Runtime()
    try:
        assert isolated.inherit_env is False
        assert inherited.inherit_env is True

        # Poisoned C2_* env vars and env files affect the inheriting Runtime
        # while leaving the isolated Runtime completely unaffected.
        assert isolated.local_endpoint_context() is not None
        isolated.set_client()
        isolated.set_server()
        with pytest.raises(ValueError):
            inherited.set_client()
        with pytest.raises(ValueError):
            inherited.set_server()
        with pytest.raises(ValueError):
            inherited.local_endpoint_context()

        if os.name != 'nt':
            isolated.set_local_endpoint(root=str(custom_root))
            assert isolated.local_endpoint_context().root == str(custom_root)

        isolated.set_server(
            memory_budget_bytes=32 * 1024**2,
            max_payload_size=16 * 1024**2,
        )
        isolated.set_client(
            memory_budget_bytes=16 * 1024**2,
            max_outstanding_calls=64,
        )

        # Without an explicit relay anchor, poisoned C2_RELAY_ANCHOR_ADDRESS is ignored.
        with pytest.raises(LookupError, match='not registered locally'):
            isolated.connect(Echo, name='missing')

        isolated.register(Echo, EchoResource('first:'), name='echo')
        with isolated.connect(Echo, name='echo', address=isolated.server_address()) as proxy:
            assert proxy.echo('hello') == 'first:hello'

        stats = isolated.memory_stats()
        assert stats['server']['memory']['limit_bytes'] == 32 * 1024**2
        assert stats['client']['memory']['limit_bytes'] == 16 * 1024**2
        assert isolated.call_execution_snapshot()['client']['max_operations'] == 64

        # Completed shutdown swaps the native RuntimeSession and must preserve inherit_env=False.
        outcome = isolated.shutdown()
        assert outcome['completed'] is True
        assert isolated.inherit_env is False

        if os.name != 'nt':
            assert isolated.local_endpoint_context().root == str(custom_root)
        with pytest.raises(LookupError, match='not registered locally'):
            isolated.connect(Echo, name='missing')

        isolated.register(Echo, EchoResource('second:'), name='echo')
        with isolated.connect(Echo, name='echo', address=isolated.server_address()) as proxy:
            assert proxy.echo('again') == 'second:again'

        stats_after = isolated.memory_stats()
        assert stats_after['server']['memory']['limit_bytes'] == 32 * 1024**2
        assert stats_after['client']['memory']['limit_bytes'] == 16 * 1024**2
        assert isolated.call_execution_snapshot()['client']['max_operations'] == 64

        # Explicit relay anchor override is still honored on an isolated Runtime,
        # and clearing it returns to direct-only instead of reading process env.
        assert isolated.shutdown()['completed'] is True
        isolated.set_relay_anchor('http://127.0.0.1:1')
        with pytest.raises(cc.error.CCBaseError):
            isolated.connect(Echo, name='missing', timeout=0.2)
        isolated.set_relay_anchor(None)
        with pytest.raises(LookupError, match='not registered locally'):
            isolated.connect(Echo, name='missing')
    finally:
        isolated.shutdown()
        inherited.shutdown()


def test_runtime_inherit_env_false_ignores_valid_dotenv_while_default_observes_it(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    for key in tuple(os.environ):
        if key.startswith('C2_') and key != 'C2_IPC_ROOT':
            monkeypatch.delenv(key)
    dotenv_lines = [
        'C2_MEMORY_BUDGET_BYTES=4194304',
        'C2_MAX_PAYLOAD_SIZE=2097152',
        'C2_RELAY_ANCHOR_ADDRESS=http://127.0.0.1:1',
    ]
    dotenv_ipc_root = tmp_path / 'dotenv-ipc'
    if os.name != 'nt':
        dotenv_ipc_root.mkdir()
        dotenv_lines.append(f'C2_IPC_ROOT={dotenv_ipc_root}')
    (tmp_path / '.env').write_text('\n'.join(dotenv_lines) + '\n', encoding='utf-8')
    monkeypatch.chdir(tmp_path)

    isolated = cc.Runtime(inherit_env=False)
    inherited = cc.Runtime()
    iso_root = tmp_path / 'iso'
    inh_root = tmp_path / 'inh'
    iso_root.mkdir()
    inh_root.mkdir()
    try:
        if os.name != 'nt':
            assert isolated.local_endpoint_context().root != str(dotenv_ipc_root)
            assert inherited.local_endpoint_context().root == str(dotenv_ipc_root)
            isolated.set_local_endpoint(root=str(iso_root))
            inherited.set_local_endpoint(root=str(inh_root))

        # Isolated ignores .env relay anchor and capacity overrides.
        with pytest.raises(LookupError, match='not registered locally'):
            isolated.connect(Echo, name='missing')
        isolated.register(Echo, EchoResource('iso:'), name='echo')
        with isolated.connect(Echo, name='echo', address=isolated.server_address()) as proxy:
            assert proxy.echo('ok') == 'iso:ok'
        assert isolated.memory_stats()['server']['memory']['limit_bytes'] == 16 * 1024**3
        assert isolated.memory_stats()['client']['memory']['limit_bytes'] == 16 * 1024**3

        # Inheriting Runtime observes .env relay anchor and capacity overrides.
        with pytest.raises(cc.error.CCBaseError):
            inherited.connect(Echo, name='missing', timeout=0.2)
        inherited.set_relay_anchor(None)
        # Clear relay anchor via a non-env-file override for server registration check:
        # start() itself freezes the server domain from .env without contacting the relay.
        inherited.start()
        assert inherited.memory_stats()['server']['memory']['limit_bytes'] == 4 * 1024**2
    finally:
        isolated.shutdown()
        inherited.shutdown()


def test_runtime_inherit_env_false_ignores_malformed_c2_env_file(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    malformed = tmp_path / 'malformed.env'
    malformed.write_text('C2_MEMORY_BUDGET_BYTES="unterminated\n', encoding='utf-8')
    monkeypatch.setenv('C2_ENV_FILE', str(malformed))
    isolated = cc.Runtime(inherit_env=False)
    inherited = cc.Runtime()
    try:
        assert isolated.local_endpoint_context() is not None
        isolated.set_client()
        isolated.set_server()
        with pytest.raises(ValueError, match='failed to parse env file'):
            inherited.local_endpoint_context()
        with pytest.raises(ValueError, match='failed to parse env file'):
            inherited.set_client()
    finally:
        isolated.shutdown()
        inherited.shutdown()


def test_runtime_session_preserves_inherit_env_and_use_process_relay_anchor_across_swap() -> None:
    runtime = cc.Runtime(inherit_env=False)
    try:
        custom = RuntimeSession(use_process_relay_anchor=False, inherit_env=False)
        assert custom.use_process_relay_anchor is False
        assert custom.inherit_env is False
        runtime._runtime_session = custom  # noqa: SLF001
        outcome = runtime.shutdown()
        assert outcome['completed'] is True
        assert runtime._runtime_session is not custom  # noqa: SLF001
        assert runtime._runtime_session.use_process_relay_anchor is False  # noqa: SLF001
        assert runtime._runtime_session.inherit_env is False  # noqa: SLF001
        assert runtime.inherit_env is False
    finally:
        runtime.shutdown()
