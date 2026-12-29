import pytest

import c_two as cc
from c_two import error
from c_two.crm.payload_plan import PayloadBinding, PayloadPlanKind, no_payload_binding
from c_two.crm.transferable import _build_transfer_wrapper
from c_two.transport.server.native import NativeServerBridge


def test_registration_rejects_borrowed_input_without_explicit_fastdb_binding():
    @cc.crm(namespace='test.input_lifetime', version='0.1.0')
    class Total:
        def total(self, values: list[int]) -> int: ...

    class Resource:
        def total(self, values: list[int]) -> int:
            return sum(values)

    bridge = NativeServerBridge(object(), local_copy_tracker=object())
    with pytest.raises(ValueError, match="input_lifetime BORROWED for 'total' requires an explicit FastDB"):
        bridge.register_crm(Total, Resource(), name='total', input_lifetime={'total': 'borrowed'})
    assert bridge.names == []


def test_borrowed_transfer_wrapper_rejects_non_fdb_payload_binding():
    class Resource:
        def total(self, values):
            return None

    class Contract:
        direction = '<-'
        resource = Resource()

    def total(self, values):
        return None

    binding = PayloadBinding(
        kind=PayloadPlanKind.PYTHON_PICKLE,
        serialize=lambda *values: b'',
        deserialize=lambda data: (),
        label='fake.python_pickle.with_view',
    )
    wrapped = _build_transfer_wrapper(
        total,
        input=binding,
        output=no_payload_binding(),
    )
    released = []

    with pytest.raises(error.SerializationError) as raised:
        wrapped(
            Contract(),
            memoryview(b'payload'),
            _release_fn=lambda: released.append(True),
            _c2_input_buffer_mode='borrowed',
        )

    assert released == [True]
    assert raised.value.code == error.ErrorCode.ResourceInputDeserializing
    assert 'explicit FastDB Payload binding' in raised.value.message
