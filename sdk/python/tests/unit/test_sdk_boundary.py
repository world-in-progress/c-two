"""Public SDK surfaces and dependencies across the Core boundary."""

from __future__ import annotations

import ast
from inspect import Parameter, signature
from pathlib import Path

import pytest

try:
    import tomllib
except ModuleNotFoundError:  # pytest already depends on tomli on Python 3.10.
    import tomli as tomllib


def test_import_does_not_expose_logo_banner():
    import c_two

    assert not hasattr(c_two, "LOGO" + "_UNICODE")



def test_top_level_exposes_register_concurrency_facade():
    import c_two as cc
    import c_two.contract
    from c_two.transport.server.scheduler import ConcurrencyConfig

    assert cc.ConcurrencyConfig is ConcurrencyConfig
    assert 'ConcurrencyConfig' in cc.__all__

    cfg = cc.ConcurrencyConfig(mode='parallel')
    assert cfg.mode == 'parallel'



def test_contract_module_exposes_projection_tools():
    import c_two as cc
    import c_two.contract
    from c_two.crm.descriptor import (
        diagnostics,
        export_descriptor,
        release_ref,
    )

    assert cc.contract.diagnostics is diagnostics
    assert cc.contract.export_descriptor is export_descriptor
    assert cc.contract.release_ref is release_ref
    assert {
        'diagnostics',
        'export_descriptor',
        'release_ref',
    } <= set(cc.contract.__all__)



def test_payload_abi_internals_are_not_public_sdk_surface():
    import importlib.util

    import c_two as cc

    import c_two.contract

    forbidden = {
        'CodecBinding',
        'CodecRef',
        'MethodCodecShape',
        'PayloadAbiBinding',
        'PayloadAbiRef',
        'bind_' + 'codec',
        'use_' + 'codec',
        'MethodPayloadAbiShape',
        'MethodParameterShape',
    }

    assert forbidden.isdisjoint(set(cc.__all__))
    for name in forbidden:
        assert not hasattr(cc, name)

    removed_package = 'c_two.' + 'pro' + 'viders'
    assert importlib.util.find_spec(removed_package) is None



def test_retired_codes_are_reserved_in_the_native_and_public_registries():
    from c_two import _native
    from c_two.error import ErrorCode

    reserved_codes = {704, 706, 711}
    assert reserved_codes.isdisjoint(code for code, _side, _stage in _native.error_registry().values())
    assert reserved_codes.isdisjoint(member.value for member in ErrorCode)



def test_registry_does_not_import_http_transports():
    registry = Path(__file__).resolve().parents[2] / 'src/c_two/transport/registry.py'
    tree = ast.parse(registry.read_text(encoding='utf-8'))
    imports = {
        alias.name
        for node in ast.walk(tree) if isinstance(node, ast.Import)
        for alias in node.names
    } | {
        f'{node.module}.{alias.name}'
        for node in ast.walk(tree) if isinstance(node, ast.ImportFrom) and node.level == 0
        for alias in node.names
    }
    forbidden = ('http.client', 'httpx', 'requests', 'urllib.request', 'urllib.error')
    assert not {
        name for name in imports
        if any(name == module or name.startswith(f'{module}.') for module in forbidden)
    }


def test_contract_release_identity_matches_native_authority():
    import json

    import c_two as cc
    from c_two import _native

    @cc.crm(namespace='test.boundary', version='0.1.0')
    class Ping:
        def ping(self) -> None: ...

    exported = cc.contract.export_descriptor(Ping).encode()
    assert json.loads(cc.contract.release_ref(Ping)) == json.loads(
        _native.contract_release_ref_json(exported),
    )


def test_server_bridge_requires_session_and_explicit_route_name():
    from c_two.transport import Server

    assert tuple(signature(Server).parameters) == ('runtime_session', 'local_copy_tracker')
    route = signature(Server.register_crm).parameters['name']
    assert route.kind is Parameter.KEYWORD_ONLY
    assert route.default is Parameter.empty


def test_native_acquisition_requires_complete_contract():
    from c_two import _native

    for acquire in (
        _native.RuntimeSession.acquire_ipc_client,
        _native.RuntimeSession.connect_via_relay,
        _native.RuntimeSession.connect_explicit_relay_http,
    ):
        parameters = signature(acquire).parameters
        for name in ('route_name', 'crm_ns', 'crm_name', 'crm_ver', 'abi_hash', 'signature_hash'):
            assert parameters[name].default is Parameter.empty


def test_bound_calls_have_no_route_argument():
    from c_two import _native
    from c_two.transport import CRMProxy

    assert tuple(signature(CRMProxy.call).parameters) == ('self', 'method_name', 'data')
    assert tuple(signature(_native.CoreClient.call).parameters) == (
        'self', 'method_name', 'data', 'call_id',
    )
    assert tuple(signature(_native.NativePreparedCall.call).parameters) == (
        'self', 'data', 'release_input',
    )
    assert signature(CRMProxy.ipc).parameters['name'].default is Parameter.empty
    assert not hasattr(CRMProxy, 'relay')


def test_route_concurrency_wrapper_cannot_close_registration():
    from c_two import _native
    from c_two.transport.server.scheduler import Scheduler

    for surface in (Scheduler, _native.RouteConcurrency):
        assert not hasattr(surface, 'close')
        assert not hasattr(surface, 'shutdown')


def test_native_transport_production_dependencies_go_through_core():
    manifest = Path(__file__).resolve().parents[2] / 'native/Cargo.toml'
    _assert_no_native_transport_dependencies(manifest.read_text(encoding='utf-8'))


@pytest.mark.parametrize('mode', ['ipc', 'http'])
def test_crm_proxy_does_not_pass_route_name_into_native_call(mode):
    from c_two.transport.client.proxy import CRMProxy

    class RouteBoundClientSpy:
        def __init__(self):
            self.calls = []

        def call(self, method_name, data):
            self.calls.append((method_name, data))
            return b'response'

    client = RouteBoundClientSpy()
    proxy = getattr(CRMProxy, mode)(client, 'already-bound-route')
    try:
        for payload in (None, b'request', bytearray(), memoryview(b'request')):
            assert proxy.call('method', payload) == b'response'
            method, forwarded = client.calls[-1]
            assert method == 'method'
            if payload is None:
                assert forwarded == b''
            else:
                assert forwarded is payload
    finally:
        proxy.terminate()



def test_python_native_does_not_expose_legacy_shutdown_signal_payloads():
    from c_two import _native

    assert not hasattr(_native, "SHUTDOWN_CLIENT_BYTES")
    assert not hasattr(_native, "SHUTDOWN_ACK_BYTES")



def _assert_no_native_transport_dependencies(cargo: str) -> None:
    manifest = tomllib.loads(cargo)
    tables = [manifest, *manifest.get("target", {}).values()]
    dependencies = {
        spec.get("package", name) if isinstance(spec, dict) else name
        for table in tables
        for kind in ("dependencies", "build-dependencies")
        for name, spec in table.get(kind, {}).items()
    }
    forbidden = dependencies & {"c2-server", "c2-http", "c2-ipc", "c2-mesh"}
    assert not forbidden, f"PyO3 production dependencies must go through Core: {sorted(forbidden)}"



def test_native_transport_dependencies_allow_dev_tables():
    _assert_no_native_transport_dependencies('''
        [package]
        name = "boundary-test"
        description = "Native transport crates are development fixtures"
        [dependencies]
        c2-core = "0.1.0" # c2-ipc is reached through Core in production
        [dev-dependencies]
        c2-ipc = "0.1.0"
        c2-server = "0.1.0"
        c2-mesh = "0.1.0"
        [target.'cfg(windows)'.dev-dependencies]
        c2-http = "0.1.0"
    ''')



@pytest.mark.parametrize("crate", ("c2-server", "c2-http", "c2-ipc", "c2-mesh"))
@pytest.mark.parametrize("table", (
    "dependencies",
    "build-dependencies",
    "target.'cfg(windows)'.dependencies",
    'target."cfg(unix)".build-dependencies',
))
@pytest.mark.parametrize("renamed", (False, True))
def test_native_transport_dependencies_reject_production_tables(crate, table, renamed):
    dependency = (
        f'transport = {{ package = "{crate}", version = "0.1.0" }}'
        if renamed else f'{crate} = "0.1.0"'
    )
    with pytest.raises(AssertionError, match=crate):
        _assert_no_native_transport_dependencies(f"[{table}]\n{dependency}\n")
