# tests/unit/test_held_result.py
import gc
import sys
import traceback
import warnings
import pytest


class TestHeldResultBasic:
    """HeldResult lifecycle: access, release, double-release."""

    def test_access_value(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult(42)
        assert hr.value == 42

    def test_release_clears_value(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('data')
        hr.release()
        with pytest.raises(Exception):
            _ = hr.value

    def test_double_release_is_noop(self):
        from c_two.crm.transferable import HeldResult
        count = []
        hr = HeldResult(99, invalidate_cb=count.append)
        hr.release()
        hr.release()
        assert count == [99]

    def test_context_manager(self):
        from c_two.crm.transferable import HeldResult
        with HeldResult('ctx') as held:
            assert held.value == 'ctx'
        with pytest.raises(Exception):
            _ = held.value

    def test_context_manager_preserves_body_and_release_errors(self):
        from c_two.crm.transferable import HeldResult

        body_error = ValueError('body failed')
        prior = KeyError('body context')
        explicit_cause = LookupError('body cause')

        def invalidate(_):
            raise RuntimeError('cleanup failed')

        with pytest.raises(ValueError, match='body failed') as raised:
            with HeldResult('value', invalidate_cb=invalidate):
                try:
                    raise prior
                except KeyError:
                    raise body_error from explicit_cause

        assert raised.value is body_error
        assert body_error.__cause__ is explicit_cause
        from c_two.error import SerializationError

        cleanup = body_error.__context__
        assert isinstance(cleanup, SerializationError)
        assert isinstance(cleanup.__cause__, RuntimeError)
        assert str(cleanup.__cause__) == 'cleanup failed'
        assert cleanup.__context__ is prior
        if sys.version_info >= (3, 11):
            assert 'cleanup failed' in ''.join(traceback.format_exception(body_error))

    def test_del_warns_if_not_released(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('leak')
        with warnings.catch_warnings(record=True) as w:
            warnings.simplefilter('always')
            hr.__del__()
            assert len(w) == 1
            assert 'HeldResult' in str(w[0].message)
            assert issubclass(w[0].category, ResourceWarning)

    def test_gc_releases_hold_when_resource_warning_is_an_error(self, monkeypatch):
        from c_two.crm.transferable import HeldResult

        events = []
        reported = []
        orig_hook = sys.unraisablehook

        def report(error):
            from_del = error.object is HeldResult.__del__ or (
                error.object is None
                and isinstance(error.err_msg, str)
                and 'HeldResult.__del__' in error.err_msg
            )
            if (
                from_del
                and 'HeldResult was garbage-collected without release()'
                in str(error.exc_value)
            ):
                reported.append(error.exc_type)
            else:
                orig_hook(error)

        monkeypatch.setattr(sys, 'unraisablehook', report)
        cycle = []

        def invalidate(value, cycle=cycle):
            events.append(('invalidate', value))
            cycle.clear()

        held = HeldResult('value', invalidate_cb=invalidate)
        cycle.append(held)
        with warnings.catch_warnings():
            warnings.simplefilter('error', ResourceWarning)
            del held, cycle, invalidate
            gc.collect()

        assert events == [('invalidate', 'value')]
        assert reported == [ResourceWarning]

    def test_del_no_warn_if_already_released(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('ok')
        hr.release()
        with warnings.catch_warnings(record=True) as w:
            warnings.simplefilter('always')
            hr.__del__()
            assert len(w) == 0


    def test_del_reports_prior_release_rejected_before_invalidation(self):
        from c_two.crm.transferable import HeldResult

        class Response:
            is_released = False

            def release(self):
                raise BufferError('another export is active')

        held = HeldResult('value')
        held._native_response = Response()
        from c_two.error import ErrorCode, SerializationError

        with pytest.raises(SerializationError, match='another export') as failure:
            held.release()
        assert failure.value.code == ErrorCode.ClientOutputFromBuffer
        assert isinstance(failure.value.__cause__, BufferError)
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter('always')
            held.__del__()

        assert len(caught) == 2
        assert 'release() did not complete' in str(caught[0].message)
        assert 'without release()' not in str(caught[0].message)

    def test_unsafe_buffer_exposes_held_memoryview_until_release(self):
        from c_two.crm.transferable import HeldResult

        raw = memoryview(b'abc')
        hr = HeldResult('value', buffer=raw)

        assert bytes(hr.unsafe_buffer) == b'abc'
        assert not hasattr(type(hr), 'buffer')
        assert hr.value == 'value'

        hr.release()

        with pytest.raises(RuntimeError, match='buffer no longer accessible'):
            _ = hr.unsafe_buffer
        with pytest.raises(ValueError, match='released memoryview'):
            bytes(raw)

    def test_release_does_not_invalidate_external_owner_by_default(self):
        from c_two.crm.transferable import HeldResult

        class Owner:
            invalidated = False

            def invalidate(self):
                self.invalidated = True

        owner = Owner()
        HeldResult(owner).release()
        assert owner.invalidated is False

    def test_invalidation_failure_does_not_skip_local_release(self):
        from c_two.crm.transferable import HeldResult

        events = []

        def invalidate(_value):
            events.append('invalidate')
            raise RuntimeError('invalidate failed')

        class Source:
            def release(self):
                events.append('release')

        view = memoryview(b'data')
        held = HeldResult('value', buffer=view, invalidate_cb=invalidate)
        held._source_buffer = Source()

        from c_two.error import ErrorCode, SerializationError

        with pytest.raises(SerializationError, match='invalidate failed') as failure:
            held.release()
        assert failure.value.code == ErrorCode.ClientOutputFromBuffer
        assert failure.value.transport_phase is None

        assert events == ['invalidate', 'release']
        with pytest.raises(ValueError, match='released memoryview'):
            bytes(view)
        with pytest.raises(RuntimeError, match='no longer accessible'):
            _ = held.value

    def test_invalidation_and_source_release_errors_keep_primary_chain_and_run_once(self):
        from c_two.crm.transferable import HeldResult

        original = LookupError('original cause')
        original_context = KeyError('original context')
        calls = []

        def invalidate(_value):
            calls.append('invalidate')
            try:
                raise original_context
            except KeyError:
                raise ValueError('invalidator failed') from original

        class Source:
            def release(self):
                calls.append('release')
                try:
                    raise OSError('cleanup context')
                except OSError:
                    raise RuntimeError('cleanup failed')

        held = HeldResult('value', invalidate_cb=invalidate)
        held._source_buffer = Source()
        from c_two.error import SerializationError

        with pytest.raises(SerializationError, match='invalidator failed') as raised:
            held.release()
        primary = raised.value.__cause__
        assert isinstance(primary, ValueError)
        assert primary.__cause__ is original
        assert isinstance(primary.__context__, RuntimeError)
        assert str(primary.__context__) == 'cleanup failed'
        assert isinstance(primary.__context__.__context__, OSError)
        assert primary.__context__.__context__.__context__ is original_context
        if sys.version_info >= (3, 11):
            assert any('cleanup failed' in note for note in primary.__notes__)
        held.release()
        assert calls == ['invalidate', 'release']


def test_held_result_constructor_exposes_buffer_and_invalidator():
    from inspect import signature

    from c_two import HeldResult

    assert tuple(signature(HeldResult).parameters) == ('value', 'buffer', 'invalidate_cb')


class TestHoldFunction:
    """cc.hold() retains the result of a bound CRM call."""

    def test_hold_rejects_unbound_function(self):
        from c_two.crm.transferable import hold

        def standalone(x):
            return x

        with pytest.raises(TypeError, match='bound'):
            hold(standalone)

    def test_hold_rejects_non_callable(self):
        from c_two.crm.transferable import hold

        with pytest.raises(TypeError):
            hold(42)

    def test_hold_preserves_args_and_direct_result_identity(self):
        import c_two as cc
        from c_two.transport.client.proxy import CRMProxy

        @cc.crm(namespace='test.hold', version='0.1.0')
        class Compute:
            def compute(self, first: object, second: object) -> object: ...

        class Resource:
            def compute(self, first, second):
                assert first is one
                assert second is two
                return result

        one, two, result = object(), object(), object()
        proxy = Compute()
        proxy.client = CRMProxy.thread_local(Resource())
        with proxy, cc.hold(proxy.compute)(one, two) as held:
            assert held.value is result
