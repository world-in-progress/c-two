"""Run each fork scenario in a fresh interpreter with its own process group."""

import os
import signal
import subprocess
import sys
import tempfile
from textwrap import dedent

import pytest


pytestmark = pytest.mark.platform('posix')


def _run_scenario(source):
    with tempfile.TemporaryDirectory(dir='/tmp') as root:
        proc = subprocess.Popen(
            [sys.executable, '-c', _HELPERS + dedent(source), root],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            stdout, stderr = proc.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            stdout, stderr = proc.communicate()
            pytest.fail(f'fork scenario exceeded 15 seconds\n{stdout}\n{stderr}')
        finally:
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                proc.wait()
        assert proc.returncode == 0, f'{stdout}\n{stderr}'
        assert 'Traceback' not in stderr, stderr


_HELPERS = dedent('''
    import os
    import sys
    from collections.abc import Iterator

    import c_two as cc

    def define_ping():
        @cc.crm(namespace='tests', version='1.0.0')
        class Ping:
            def ping(self) -> str: ...

            @cc.stream
            def samples(self) -> Iterator[int]: ...

            @cc.topic
            def events(self) -> str: ...

        class Server:
            def ping(self):
                return 'pong'

            def samples(self):
                yield 1
                yield 2

        return Ping, Server

    def reject(operation):
        try:
            operation()
        except cc.error.CoreError as exc:
            assert isinstance(exc, RuntimeError)
            assert exc.category == 'lifecycle', exc
            assert exc.lifecycle_kind == 'forked_process', exc
            assert str(os.getpid()) in str(exc), exc
            assert str(os.getppid()) in str(exc), exc
        else:
            raise AssertionError(f'{operation!r} accepted a forked child')

    def wait_success(pid):
        _, status = os.waitpid(pid, 0)
        assert status == 0, status

    def runtime_at(root):
        runtime = cc.Runtime()
        runtime.set_local_endpoint(root=root)
        return runtime

    def register(server):
        server.set_relay_anchor(None)
        server.register(Ping, Server(), name='fork-ping')
        return server.server_address()

    def connect(client, address):
        return client.connect(Ping, name='fork-ping', address=address)
''')


def test_fork_after_import_allows_child_to_start_ipc():
    _run_scenario('''
        pid = os.fork()
        if pid == 0:
            Ping, Server = define_ping()
            root = sys.argv[1]
            server = runtime_at(root)
            client = runtime_at(root)
            proxy = connect(client, register(server))
            assert proxy.ping() == 'pong'
            cc.close(proxy)
            assert client.shutdown()['completed']
            assert server.shutdown()['completed']
            sys.exit(0)
        wait_success(pid)
    ''')


def test_fork_after_initialization_refuses_under_inherited_locks_and_runs_atexit():
    _run_scenario('''
        from c_two.transport import registry

        default = registry._get_default_runtime()
        runtime = cc.Runtime()
        # Deliberately inherit both locks in their locked state.
        registry._default_runtime_lock.acquire()
        runtime._lock.acquire()
        pid = os.fork()
        if pid == 0:
            reject(registry.memory_stats)
            reject(default.shutdown)
            reject(runtime.connection_events)
            reject(runtime.shutdown)
            reject(cc.Runtime)
            sys.exit(0)
        registry._default_runtime_lock.release()
        runtime._lock.release()
        wait_success(pid)
        assert runtime.shutdown()['completed']
    ''')


def test_fork_with_live_ipc_preserves_parent_host_and_route():
    _run_scenario('''
        Ping, Server = define_ping()
        root = sys.argv[1]
        server = runtime_at(root)
        client = runtime_at(root)
        server.set_relay_anchor(None)
        registration = server.register(Ping, Server(), name='fork-ping')
        publisher = registration.publisher('events')
        address = server.server_address()
        proxy = connect(client, address)
        assert proxy.ping() == 'pong'
        stream = proxy.samples()
        assert next(stream) == 1
        subscription = proxy.events()

        pid = os.fork()
        if pid == 0:
            reject(proxy.ping)
            reject(lambda: connect(client, address))
            reject(server.shutdown)
            reject(stream.close)
            reject(subscription.close)
            reject(cc.Runtime)
            # Drop inherited handles before normal interpreter teardown.
            del stream, subscription, publisher, registration, proxy, client, server
            sys.exit(0)

        wait_success(pid)
        assert next(stream) == 2
        assert stream.close()['completed']
        publisher.publish('parent')
        assert next(subscription).value == 'parent'
        assert subscription.close()['completed']
        second = runtime_at(root)
        second_proxy = connect(second, address)
        assert second_proxy.ping() == 'pong'
        cc.close(second_proxy)
        cc.close(proxy)
        assert second.shutdown()['completed']
        assert client.shutdown()['completed']
        assert server.shutdown()['completed']
    ''')
