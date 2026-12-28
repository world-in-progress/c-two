"""Registration projects a single contract and method order to Core."""

from collections.abc import Iterator
import json
import pickle

import pytest

import c_two as cc
from c_two import _native
from c_two._call_context import _run_in_call_context
from c_two.crm.contract import crm_contract
from c_two.transport.server.native import NativeServerBridge


class CapturedRegistration:
    def register_route(
        self, name, dispatch, methods, access, mode, pending, workers,
        crm_ns, crm_name, crm_ver, abi_hash, signature_hash, descriptor_json,
        topics, capacity, initial,
    ):
        self.dispatch = dispatch
        self.methods = methods
        self.access = access
        self.identity = (crm_ns, crm_name, crm_ver, abi_hash, signature_hash)
        self.descriptor = json.loads(descriptor_json)
        return {}, object(), object()


class Request(bytearray):
    released = False

    def release(self):
        self.released = True


def test_dispatch_indexes_registered_unary_and_stream_methods():
    @cc.crm(namespace='test.dispatch', version='0.1.0')
    class Mixed:
        @cc.stream
        def steps(self, prefix: str) -> Iterator[str]: ...

        @cc.read
        def fetch(self) -> str: ...

        @cc.on_shutdown
        def cleanup(self) -> None: ...

    class Resource:
        def fetch(self):
            return 'unary'

        def steps(self, prefix):
            yield prefix + cc.current_call_context().metadata['trace']

    native = CapturedRegistration()
    bridge = NativeServerBridge(native, local_copy_tracker=object())
    bridge.register_crm(Mixed, Resource(), name='mixed')

    assert native.methods == ['fetch', 'steps']
    assert native.access == {0: 'read', 1: 'write'}
    assert [method['name'] for method in native.descriptor['methods']] == native.methods
    assert native.identity == crm_contract(Mixed).native_args()
    # Altering class metadata after registration cannot change native dispatch.
    Mixed.fetch.__cc_stream__ = True
    Mixed.steps.__cc_stream__ = False

    unary = Request()
    assert pickle.loads(native.dispatch('mixed', 0, unary)) == 'unary'
    assert unary.released

    request = Request(pickle.dumps('value:'))
    context = cc.CallContext('mixed', 'steps', 'server_stream', None, {'trace': 'stream'})
    stream = _run_in_call_context(context, native.dispatch, ('mixed', 1, request))
    try:
        assert request.released
        has_item, item = stream.step()
        assert has_item
        assert pickle.loads(item) == 'value:stream'
    finally:
        stream.close()


def test_portable_registration_derives_one_descriptor_and_uses_its_fingerprints(monkeypatch):
    @cc.crm(namespace='test.dispatch', version='0.1.0')
    class Portable:
        def ping(self) -> None: ...

    expected = crm_contract(Portable).native_args()
    derive = _native.derive_portable_contract_fingerprints
    candidates = []

    def record_derive(candidate):
        candidates.append(json.loads(candidate))
        return derive(candidate)

    monkeypatch.setattr(_native, 'derive_portable_contract_fingerprints', record_derive)
    native = CapturedRegistration()
    bridge = NativeServerBridge(native, local_copy_tracker=object())
    bridge.register_crm(Portable, Portable(), name='portable')

    assert len(candidates) == 1
    assert candidates[0]['crm'] == native.descriptor['crm']
    assert candidates[0]['methods'] == native.descriptor['methods']
    assert native.identity == expected
    assert native.descriptor['fingerprints'] == {
        'abi_hash': expected[3], 'signature_hash': expected[4],
    }
    assert bridge.get_local_slot_info('portable')[2].native_args() == expected


def test_dispatch_rejects_non_bytes_unary_returns():
    def method(data, *, _release_fn, _c2_input_buffer_mode, _detach_input, _response_sink=None):
        return ('not', 'serialized-bytes')

    bridge = NativeServerBridge(object(), local_copy_tracker=object())
    dispatch = bridge._make_dispatcher('non-bytes', (('echo', method, 'view', False),))
    request = Request()
    with pytest.raises(TypeError, match='must return serialized bytes'):
        dispatch('non-bytes', 0, request)
    assert request.released
