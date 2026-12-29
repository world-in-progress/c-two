from __future__ import annotations

import inspect

from .meta import _TOPIC_ATTR, get_shutdown_method


def rpc_method_names(crm_class: type) -> list[str]:
    """Return the public RPC method names for a CRM contract class."""
    return _rpc_method_names(crm_class, get_shutdown_method(crm_class))


def _rpc_method_names(crm_class: type, shutdown_method: str | None) -> list[str]:
    explicit_methods = getattr(crm_class, '__cc_rpc_methods__', None)
    if explicit_methods is not None:
        return [name for name in explicit_methods if name != shutdown_method]
    names = [
        name
        for name, member in inspect.getmembers(crm_class, predicate=inspect.isfunction)
        if (
            not name.startswith('_')
            and name != shutdown_method
            and not getattr(member, _TOPIC_ATTR, False)
        )
    ]
    return sorted(names)
