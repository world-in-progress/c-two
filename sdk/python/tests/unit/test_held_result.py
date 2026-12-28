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
        hr = HeldResult(42, release_cb=None)
        assert hr.value == 42

    def test_release_clears_value(self):
        from c_two.crm.transferable import HeldResult
        released = []
        hr = HeldResult('data', release_cb=lambda: released.append(True))
        hr.release()
        assert released == [True]
        with pytest.raises(Exception):
            _ = hr.value

    def test_double_release_is_noop(self):
        from c_two.crm.transferable import HeldResult
        count = []
        hr = HeldResult(99, release_cb=lambda: count.append(1))
        hr.release()
        hr.release()
        assert len(count) == 1

    def test_context_manager(self):
        from c_two.crm.transferable import HeldResult
        released = []
        with HeldResult('ctx', release_cb=lambda: released.append(True)) as held:
            assert held.value == 'ctx'
        assert released == [True]
        with pytest.raises(Exception):
            _ = held.value

    def test_context_manager_preserves_body_and_release_errors(self):
        from c_two.crm.transferable import HeldResult

        body_error = ValueError('body failed')
        prior = KeyError('body context')
        explicit_cause = LookupError('body cause')

        def release():
            raise RuntimeError('cleanup failed')

        with pytest.raises(ValueError, match='body failed') as raised:
            with HeldResult('value', release_cb=release):
                try:
                    raise prior
                except KeyError:
                    raise body_error from explicit_cause

        assert raised.value is body_error
        assert body_error.__cause__ is explicit_cause
        assert isinstance(body_error.__context__, RuntimeError)
        assert str(body_error.__context__) == 'cleanup failed'
        assert body_error.__context__.__context__ is prior
        if sys.version_info >= (3, 11):
            assert 'cleanup failed' in ''.join(traceback.format_exception(body_error))

    def test_none_release_cb(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('no-shm', release_cb=None)
        hr.release()
        with pytest.raises(Exception):
            _ = hr.value

    def test_del_warns_if_not_released(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('leak', release_cb=lambda: None)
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

        def release(cycle=cycle):
            events.append('release')
            cycle.clear()

        held = HeldResult(
            'value',
            release_cb=release,
            invalidate_cb=lambda value: events.append(('invalidate', value)),
        )
        cycle.append(held)
        with warnings.catch_warnings():
            warnings.simplefilter('error', ResourceWarning)
            del held, cycle, release
            gc.collect()

        assert events == [('invalidate', 'value'), 'release']
        assert reported == [ResourceWarning]

    def test_del_no_warn_if_already_released(self):
        from c_two.crm.transferable import HeldResult
        hr = HeldResult('ok', release_cb=lambda: None)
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

    def test_release_cb_exception_is_propagated_after_owner_is_closed(self):
        from c_two.crm.transferable import HeldResult
        def bad_cb():
            raise RuntimeError('boom')
        hr = HeldResult('err', release_cb=bad_cb)
        with pytest.raises(RuntimeError, match='boom'):
            hr.release()
        with pytest.raises(Exception):
            _ = hr.value

    def test_unsafe_buffer_exposes_held_memoryview_until_release(self):
        from c_two.crm.transferable import HeldResult

        raw = memoryview(b'abc')
        hr = HeldResult('value', release_cb=raw.release, buffer=raw)

        assert bytes(hr.unsafe_buffer) == b'abc'
        assert not hasattr(type(hr), 'buffer')
        assert hr.value == 'value'

        hr.release()

        with pytest.raises(Exception):
            _ = hr.unsafe_buffer

    def test_release_does_not_invalidate_external_owner_by_default(self):
        from c_two.crm.transferable import HeldResult

        class Owner:
            invalidated = False

            def invalidate(self):
                self.invalidated = True

        owner = Owner()
        HeldResult(owner, release_cb=None).release()
        assert owner.invalidated is False

    def test_invalidation_failure_does_not_skip_local_release(self):
        from c_two.crm.transferable import HeldResult

        events = []

        def invalidate(_value):
            events.append('invalidate')
            raise RuntimeError('invalidate failed')

        def release():
            events.append('release')

        held = HeldResult(
            'value',
            release_cb=release,
            invalidate_cb=invalidate,
        )

        from c_two.error import ErrorCode, SerializationError

        with pytest.raises(SerializationError, match='invalidate failed') as failure:
            held.release()
        assert failure.value.code == ErrorCode.ClientOutputFromBuffer
        assert failure.value.transport_phase is None

        assert events == ['invalidate', 'release']
        with pytest.raises(RuntimeError, match='no longer accessible'):
            _ = held.value

    def test_manual_callback_errors_keep_primary_chain_and_run_once(self):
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

        def release():
            calls.append('release')
            try:
                raise OSError('cleanup context')
            except OSError:
                raise RuntimeError('cleanup failed')

        held = HeldResult('value', release_cb=release, invalidate_cb=invalidate)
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


class TestHoldFunction:
    """cc.hold() wraps a bound CRM method to inject _c2_buffer='hold'."""

    def test_hold_injects_c2_buffer(self):
        from c_two.crm.transferable import hold

        class FakeProxy:
            def compute(self, x, **kwargs):
                return kwargs

        proxy = FakeProxy()
        wrapped = hold(proxy.compute)
        result = wrapped(42)
        assert result['_c2_buffer'] == 'hold'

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

    def test_hold_preserves_args(self):
        from c_two.crm.transferable import hold

        class FakeProxy:
            def compute(self, a, b, **kwargs):
                return (a, b, kwargs.get('_c2_buffer'))

        proxy = FakeProxy()
        wrapped = hold(proxy.compute)
        result = wrapped(1, 2)
        assert result == (1, 2, 'hold')
