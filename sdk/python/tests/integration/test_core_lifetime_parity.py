from __future__ import annotations

import pickle

import pytest

import c_two as cc
from c_two.crm.transferable import HeldResult
from c_two.error import ErrorCode, SerializationError
from c_two.transport.registry import _reset_default_runtime
from tests.fixtures.hello import HelloImpl
from tests.fixtures.ihello import Hello


@pytest.fixture(autouse=True)
def _clean_registry():
    _reset_default_runtime()
    yield
    _reset_default_runtime()


@pytest.mark.parametrize("fail_invalidation", [False, True], ids=["success", "failure"])
def test_held_response_delegates_invalidation_before_release_to_core(fail_invalidation):
    cc.register(Hello, HelloImpl(), name="core-held")
    proxy = cc.connect(Hello, name="core-held", address=cc.server_address())
    try:
        response = proxy.client._client.call(  # noqa: SLF001
            "greeting",
            pickle.dumps("Lifetime", protocol=4),
        )
        assert hasattr(response, "invalidate_then_release")
        assert pickle.loads(bytes(response)) == "Hello, Lifetime!"
        baseline = cc.observe.memory_stats()["holds"]["active_holds"]
        response.track_retained(
            proxy.client.local_copy_tracker, "core-held", "greeting", "client_response",
        )
        assert cc.observe.memory_stats()["holds"]["active_holds"] == baseline + 1
        events: list[str] = []
        failure = RuntimeError("invalidate failed")

        def invalidator(value):
            assert cc.observe.memory_stats()["holds"]["active_holds"] == baseline + 1
            events.append(f"invalidate:{value}")
            if fail_invalidation:
                raise failure

        held = HeldResult("owner", buffer=memoryview(response), invalidate_cb=invalidator)
        held._native_response = response
        if fail_invalidation:
            with pytest.raises(SerializationError, match="invalidate failed") as caught:
                held.release()
            assert caught.value.code == ErrorCode.ClientOutputFromBuffer
            assert caught.value.__cause__ is failure
        else:
            held.release()
        assert events == ["invalidate:owner"]
        assert response.is_released
        assert cc.observe.memory_stats()["holds"]["active_holds"] == baseline
        with pytest.raises(RuntimeError, match="value no longer accessible"):
            _ = held.value
        held.release()
        response.invalidate_then_release(invalidator, "owner")
        response.release()
        assert response.is_released
        assert events == ["invalidate:owner"]
    finally:
        cc.close(proxy)
