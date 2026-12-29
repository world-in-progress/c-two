"""Python CRM bridge projected through the language-neutral C-Two Core host.

Provides the Python CRM dispatch surface while delegating registration,
transport, scheduling, and lifecycle to ``c2-core`` through PyO3.

CRM domain logic (CRM instance creation, method discovery, dispatch tables,
shutdown callbacks) remains in Python.  The native local accept loop,
frame parsing and concurrency scheduling move to Rust.
"""
from __future__ import annotations

from c_two import _native

import logging
import threading
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any, Callable

from ..._call_context import current_call_context
from ...crm.contract import CRMContract, _CRMDefinition
from ...crm.descriptor import _registration_descriptor
from ...crm.meta import get_method_access
from ...crm.payload_plan import _DeferredFastDbPlan
from ...crm.transferable import _cleanup_preserving_primary, _release_view_and_response
from ...error import CoreError
from ..input_lifetime import (
    _InputLifetime,
    normalize_input_lifetime_map,
    validate_input_lifetime_resource_contract,
)
from .._snapshots import LifecycleSnapshot, ShutdownOutcome
from .scheduler import ConcurrencyConfig, Scheduler

logger = logging.getLogger(__name__)

_DispatchEntry = tuple[str, Callable[..., object], str, bool]


@dataclass
class CRMSlot:
    """Per-CRM registration, keyed by routing name."""

    name: str
    direct_instance: object
    contract: CRMContract
    scheduler: Scheduler
    shutdown_method: str | None = None


def _close_outcome_by_route(outcome: Mapping[str, Any]) -> dict[str, Mapping[str, Any]]:
    route_outcomes = outcome.get('route_outcomes') or ()
    by_route: dict[str, Mapping[str, Any]] = {}
    for close in route_outcomes:
        if not isinstance(close, Mapping):
            continue
        route_name = close.get('route_name')
        if isinstance(route_name, str) and route_name:
            by_route[route_name] = close
    return by_route


def _close_outcome_is_hook_safe(close: Mapping[str, Any] | None) -> bool:
    """Whether one route close proves the native side reached a terminal state.

    ``local_removed`` alone is not enough: it says the route left the local
    table, not that its active callbacks drained. A route whose close reports
    an error, or whose ``active_drained`` is false (or absent, so nothing
    proved it), is still draining and must keep its Python slot so a later
    native outcome can run ``@on_shutdown`` exactly once.
    """
    if not isinstance(close, Mapping):
        return False
    if not bool(close.get('local_removed', False)):
        return False
    if not bool(close.get('active_drained', False)):
        return False
    if close.get('close_error'):
        return False
    return close.get('closed_reason') != 'registration_rollback'


class NativeServerBridge:
    """Python CRM bindings for one native runtime session.

    Manages CRM slots in Python (CRM instance creation, dispatch tables,
    shutdown callbacks) while delegating the IPC transport to the
    language-neutral Core host.
    """

    def __init__(
        self,
        runtime_session: object,
        *,
        local_copy_tracker: object | None = None,
    ) -> None:
        self._slots: dict[str, CRMSlot] = {}
        self._slots_lock = threading.Lock()

        if local_copy_tracker is None:
            from c_two._native import LocalCopyTracker
            local_copy_tracker = LocalCopyTracker()
        self._local_copy_tracker = local_copy_tracker

        self._runtime_session = runtime_session

    # ------------------------------------------------------------------
    # CRM registration
    # ------------------------------------------------------------------

    def register_crm(
        self,
        crm_class: type,
        crm_instance: object,
        concurrency: ConcurrencyConfig | None = None,
        *,
        name: str,
        input_lifetime: Mapping[str, _InputLifetime] | None = None,
        topic_capacity: Mapping[str, int] | None = None,
        initial_topics: Mapping[str, bytes] | None = None,
    ):
        _native.ensure_owner_process()
        return self._register_crm(
            _CRMDefinition.from_class(crm_class), crm_instance, concurrency,
            name=name, input_lifetime=input_lifetime, topic_capacity=topic_capacity,
            initial_topics=initial_topics,
        )

    def _register_crm(
        self,
        definition: _CRMDefinition,
        resource: object,
        concurrency: ConcurrencyConfig | None,
        *,
        name: str,
        input_lifetime: Mapping[str, _InputLifetime] | None,
        topic_capacity: Mapping[str, int] | None,
        initial_topics: Mapping[str, bytes] | None,
    ):
        if not isinstance(name, str):
            raise TypeError('name must be an explicit route name string')
        routing_name = name
        crm_class = definition.crm_class
        methods = definition.methods
        input_lifetime_map = normalize_input_lifetime_map(
            input_lifetime,
            method_names=methods,
        )
        validate_input_lifetime_resource_contract(
            crm_class,
            resource,
            input_lifetime_map,
        )
        instance = crm_class()
        object.__setattr__(instance, 'resource', resource)
        object.__setattr__(instance, 'direction', '<-')
        cc_config = concurrency or ConcurrencyConfig()
        contract, descriptor_json, portability_diagnostics = _registration_descriptor(definition)
        dispatch_entries: list[_DispatchEntry] = []
        access_map: dict[int, str] = {}
        for idx, method_name in enumerate(methods):
            method = getattr(instance, method_name)
            access_map[idx] = get_method_access(method).value
            dispatch_entries.append((
                method_name, method,
                'borrowed' if input_lifetime_map.get(method_name) == 'borrowed' else 'view',
                bool(getattr(method, '__cc_stream__', False)),
            ))

        dispatcher = self._make_dispatcher(routing_name, tuple(dispatch_entries))
        method_index = {mname: idx for idx, mname in enumerate(methods)}

        with self._slots_lock:
            if routing_name in self._slots:
                raise ValueError(f'Name already registered: {routing_name!r}')
            declared_topics = list(definition.topics)
            capacity_map = dict(topic_capacity or {})
            initial_map = {
                topic: bytes(payload)
                for topic, payload in (initial_topics or {}).items()
            }
            unknown_capacity = sorted(set(capacity_map) - set(declared_topics))
            if unknown_capacity:
                raise ValueError(
                    f'topic_capacity names topics not declared on the contract: '
                    f'{", ".join(unknown_capacity)}',
                )
            unknown_initial = sorted(set(initial_map) - set(declared_topics))
            if unknown_initial:
                raise ValueError(
                    f'initial_topics names topics not declared on the contract: '
                    f'{", ".join(unknown_initial)}',
                )
            try:
                outcome, native_concurrency, native_registration = (
                    self._runtime_session.register_route(
                        routing_name,
                        dispatcher,
                        methods,
                        access_map,
                        cc_config.mode,
                        cc_config.max_pending,
                        cc_config.max_workers,
                        *contract.native_args(),
                        descriptor_json,
                        declared_topics,
                        capacity_map,
                        initial_map,
                    )
                )
            except Exception as exc:
                semantic = exc.semantic if issubclass(type(exc), CoreError) else None  # type: ignore[attr-defined]
                if semantic is not None:
                    # Keep the canonical relay refusal message; the native
                    # CoreError stays observable as the direct cause.
                    try:
                        raise semantic from exc
                    finally:
                        del semantic
                raise
            self._slots[routing_name] = CRMSlot(
                name=routing_name,
                direct_instance=resource,
                contract=contract,
                scheduler=Scheduler(
                    native_concurrency, method_index, registration=native_registration,
                ),
                shutdown_method=definition.shutdown_method,
            )
        if outcome.get('relay_registered'):
            pickle_inputs = [
                item['method']
                for item in portability_diagnostics
                if item['code'] == 'python_only_pickle' and item['position'] == 'input'
            ]
            if pickle_inputs:
                logger.warning(
                    'Relay route %r (CRM %s) accepts pickle input for: %s. '
                    'Deserializing untrusted pickle input permits arbitrary code execution on the Host. '
                    'Use an explicit @cc.transfer(...) binding or authenticate callers before dispatch '
                    'and allow only fully trusted Python peers.',
                    routing_name,
                    contract.crm_name,
                    ', '.join(pickle_inputs),
                )
        return native_registration

    def unregister_crm(self, name: str) -> dict[str, Any]:
        _native.ensure_owner_process()
        with self._slots_lock:
            slot = self._slots.get(name)
            if slot is None:
                raise KeyError(f'Name not registered: {name!r}')

        outcome = dict(self._runtime_session.unregister_route(name))
        if not outcome.get('local_removed', False):
            raise KeyError(f'Name not registered in native server: {name!r}')
        with self._slots_lock:
            slot = self._slots.pop(name, None)
        if slot is not None:
            self._invoke_shutdown(slot)
        return outcome

    def get_local_slot_info(
        self, name: str, *, connect_attempt=None,
    ) -> tuple[object, Scheduler, CRMContract] | None:
        """Return Python dispatch glue under the native connection budget."""
        _native.ensure_owner_process()
        if connect_attempt is None:
            self._slots_lock.acquire()
        else:
            connect_attempt.acquire_lock(self._slots_lock, 'local_slot_wait')
        try:
            slot = self._slots.get(name)
        finally:
            self._slots_lock.release()
        if slot is None:
            return None
        return slot.direct_instance, slot.scheduler, slot.contract

    @property
    def names(self) -> list[str]:
        _native.ensure_owner_process()
        with self._slots_lock:
            return list(self._slots.keys())

    # ------------------------------------------------------------------
    # Lifecycle
    # ------------------------------------------------------------------

    def is_started(self) -> bool:
        """Whether the Core host is actually running.

        Delegates to the native ``Host.is_running()`` projection, so a host
        that already stopped (explicit shutdown) does not read as
        started even while this bridge object is still alive.
        """
        _native.ensure_owner_process()
        return bool(self._runtime_session.host_started)

    def lifecycle_snapshot(self) -> LifecycleSnapshot | None:
        """Thin read-only Core lifecycle observation for the bridge.

        Reports whether shutdown finished, whether the listener closed
        and whether work drained. ``None`` means no host exists.
        """
        _native.ensure_owner_process()
        return self._runtime_session.native_lifecycle_snapshot()

    def shutdown_outcome(self) -> ShutdownOutcome | None:
        """Terminal native shutdown outcome, or ``None`` while not terminal.

        Repeated observation returns the same one outcome; observing never
        initiates or consumes shutdown.
        """
        _native.ensure_owner_process()
        return self._runtime_session.native_terminal_outcome()

    def start(self) -> None:
        _native.ensure_owner_process()
        self._runtime_session.ensure_host_started()

    def shutdown(self, *, timeout: float = 30.0) -> ShutdownOutcome:
        _native.ensure_owner_process()
        with self._slots_lock:
            observed_slots = dict(self._slots)
        outcome = dict(self._runtime_session.shutdown(
            timeout_seconds=float(timeout),
        ))

        for slot in self._take_shutdown_slots(
            outcome,
            expected_slots=observed_slots,
        ):
            self._invoke_shutdown(slot)
        return outcome

    def _take_shutdown_slots(
        self,
        outcome: dict[str, Any],
        *,
        expected_slots: dict[str, CRMSlot] | None = None,
    ) -> list[CRMSlot]:
        """Consume the native journal once; the caller invokes hooks outside locks."""
        _native.ensure_owner_process()
        if not outcome['completed']:
            return []
        close_by_route = _close_outcome_by_route(outcome)
        removed_slots: list[CRMSlot] = []
        with self._slots_lock:
            for name, close in close_by_route.items():
                if _close_outcome_is_hook_safe(close):
                    if expected_slots is not None:
                        expected = expected_slots.get(name)
                        if expected is None or self._slots.get(name) is not expected:
                            continue
                    slot = self._slots.pop(name, None)
                    if slot is not None:
                        removed_slots.append(slot)
        return removed_slots

    # ------------------------------------------------------------------
    # Shutdown callback
    # ------------------------------------------------------------------

    @staticmethod
    def _invoke_shutdown(slot: CRMSlot) -> None:
        sd = slot.shutdown_method
        if sd is None:
            return
        try:
            getattr(slot.direct_instance, sd)()
        except Exception:
            logger.warning(
                'Error invoking @on_shutdown for %s', slot.name, exc_info=True,
            )

    # ------------------------------------------------------------------
    # Dispatch callable factory
    # ------------------------------------------------------------------

    def _make_dispatcher(
        self, route_name: str, dispatch_table: tuple[_DispatchEntry, ...],
    ) -> Callable[..., object]:
        """Build the Python callable passed into native route registration.

        The callable is invoked from Rust's ``spawn_blocking`` with the GIL
        held. It resolves the method, reads a view of the local request and
        passes the native response sink to unary calls.
        """
        local_copy_tracker = self._local_copy_tracker

        def dispatch(
            _route_name: str, method_idx: int,
            request_buf: object, response_sink=None,
        ) -> object:
            # Core dispatches only indices admitted with this registration.
            method_name, method, buffer_mode, is_stream = dispatch_table[method_idx]

            # 2. Buffer-mode-aware request handling
            mv = memoryview(request_buf)
            released = False

            def release_fn():
                nonlocal released
                if not released:
                    released = True
                    _release_view_and_response(mv, request_buf)

            def detach_input():
                nonlocal released
                if not released:
                    mv.release()
                    request_buf.detach_for_owned()
                    released = True

            detach = detach_input if hasattr(request_buf, 'detach_for_owned') else None
            if is_stream:
                if buffer_mode == 'borrowed' and local_copy_tracker is not None:
                    request_buf.track_retained(local_copy_tracker, route_name,
                                               method_name, 'resource_input')
                return method(
                    mv, _release_fn=release_fn, _detach_input=detach,
                    _c2_input_buffer_mode=buffer_mode,
                    _c2_call_context=current_call_context(),
                )

            if buffer_mode == 'view':
                # Pass memoryview; _release_fn releases the input buffer after deserialize.
                try:
                    result = method(
                        mv,
                        _release_fn=release_fn,
                        _detach_input=detach,
                        _response_sink=response_sink,
                        _c2_input_buffer_mode=buffer_mode,
                    )
                finally:
                    if not released:
                        release_fn()
            else:  # borrowed
                try:
                    if local_copy_tracker is not None and hasattr(request_buf, 'track_retained'):
                        request_buf.track_retained(
                            local_copy_tracker,
                            route_name,
                            method_name,
                            'resource_input',
                        )
                    result = method(
                        mv,
                        _release_fn=release_fn,
                        _detach_input=detach,
                        _response_sink=response_sink,
                        _c2_input_buffer_mode=buffer_mode,
                    )
                except BaseException as exc:
                    if not released:
                        _cleanup_preserving_primary(exc, release_fn)
                    raise
                if not released:
                    release_fn()

            # 3. crm_to_com returns serialized bytes (or None for an empty
            # response); failures raise a CCError that python_error_to_c2
            # forwards canonically. Any other return type is a broken wrapper.
            if result is None or isinstance(result, _DeferredFastDbPlan):
                return result
            if isinstance(result, (bytes, bytearray, memoryview)):
                if not result:
                    return None
                return result
            raise TypeError(
                f'CRM method {method_name!r} must return serialized bytes or '
                f'None, got {type(result).__name__}',
            )

        return dispatch
