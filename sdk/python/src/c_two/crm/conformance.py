from __future__ import annotations

import inspect
import types
from collections.abc import Generator, Iterator
from typing import Any, Union, get_args, get_origin, get_type_hints

from .contract import crm_contract_identity
from .methods import rpc_method_names
from .payload_plan import _build_plan_type, _payload_type


def validate_resource_conformance(
    crm_class: type,
    resource: object,
) -> None:
    crm_contract_identity(crm_class)
    _validate_resource_methods(crm_class, resource, rpc_method_names(crm_class))


def _validate_resource_methods(
    crm_class: type, resource: object, methods: list[str],
) -> None:
    for method_name in methods:
        _validate_method(
            crm_class,
            resource,
            method_name,
        )


def _validate_method(
    crm_class: type,
    resource: object,
    method_name: str,
) -> None:
    resource_method = getattr(resource, method_name, None)
    if resource_method is None or not callable(resource_method):
        raise TypeError(
            f'Resource {type(resource).__name__} is missing method {method_name!r} '
            f'required by CRM {crm_class.__name__}.',
        )

    crm_method = inspect.unwrap(getattr(crm_class, method_name))
    crm_signature = inspect.signature(crm_method)
    resource_signature = inspect.signature(inspect.unwrap(resource_method))
    crm_params = _callable_params(crm_signature, skip_self=True)
    resource_params = _callable_params(resource_signature, skip_self=False)
    _validate_parameter_shape(method_name, crm_params, resource_params)
    _validate_annotations(
        method_name,
        crm_method,
        resource_method,
        crm_params,
        resource_params,
    )


def _callable_params(
    signature: inspect.Signature,
    *,
    skip_self: bool,
) -> list[inspect.Parameter]:
    params = list(signature.parameters.values())
    if skip_self and params and params[0].name in {'self', 'cls'}:
        params = params[1:]
    return params


def _validate_parameter_shape(
    method_name: str,
    crm_params: list[inspect.Parameter],
    resource_params: list[inspect.Parameter],
) -> None:
    resource_positional = [
        param
        for param in resource_params
        if param.kind in {
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        }
    ]
    has_varargs = any(
        param.kind is inspect.Parameter.VAR_POSITIONAL
        for param in resource_params
    )
    required_positional = [
        param
        for param in resource_positional
        if param.default is inspect.Parameter.empty
    ]
    required_keyword_only = [
        param
        for param in resource_params
        if (
            param.kind is inspect.Parameter.KEYWORD_ONLY
            and param.default is inspect.Parameter.empty
        )
    ]

    if len(required_positional) > len(crm_params):
        raise TypeError(
            f'{method_name} parameter count mismatch: resource requires '
            f'{len(required_positional)} positional parameters but CRM exposes '
            f'{len(crm_params)}.',
        )
    if len(resource_positional) < len(crm_params) and not has_varargs:
        raise TypeError(
            f'{method_name} parameter count mismatch: resource accepts '
            f'{len(resource_positional)} positional parameters but CRM exposes '
            f'{len(crm_params)}.',
        )
    if required_keyword_only:
        names = ', '.join(param.name for param in required_keyword_only)
        raise TypeError(
            f'{method_name} has required resource keyword-only parameters '
            f'not exposed by CRM: {names}.',
        )

    for crm_param, resource_param in zip(crm_params, resource_positional):
        if (
            resource_param.kind is not inspect.Parameter.POSITIONAL_ONLY
            and crm_param.name != resource_param.name
        ):
            raise TypeError(
                f'{method_name} parameter name mismatch: CRM exposes '
                f'{crm_param.name!r} but resource uses {resource_param.name!r}.',
            )


def _validate_annotations(
    method_name: str,
    crm_method: object,
    resource_method: object,
    crm_params: list[inspect.Parameter],
    resource_params: list[inspect.Parameter],
) -> None:
    crm_hints = _type_hints(crm_method, method_name, 'CRM')
    resource_hints = _type_hints(resource_method, method_name, 'resource')
    resource_positional = [
        param
        for param in resource_params
        if param.kind in {
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        }
    ]

    for crm_param, resource_param in zip(crm_params, resource_positional):
        if resource_param.name not in resource_hints:
            continue
        crm_annotation = _normalize_annotation(crm_hints.get(crm_param.name))
        resource_annotation = _normalize_annotation(resource_hints[resource_param.name])
        if crm_annotation != resource_annotation:
            raise TypeError(
                f'{method_name}.{crm_param.name} annotation mismatch: CRM '
                f'{_annotation_name(crm_annotation)}, resource '
                f'{_annotation_name(resource_annotation)}.',
            )

    if 'return' in resource_hints:
        crm_return = _normalize_annotation(crm_hints.get('return'))
        resource_return = _normalize_annotation(resource_hints['return'])
        if not _return_annotations_compatible(crm_method, crm_return, resource_return):
            raise TypeError(
                f'{method_name} return annotation mismatch: CRM '
                f'{_annotation_name(crm_return)}, resource '
                f'{_annotation_name(resource_return)}.',
            )


def _is_fastdb_return_item(annotation: object) -> bool:
    payload_type = _payload_type()
    plan_type = _build_plan_type()
    if payload_type is None or plan_type is None:
        return False
    if annotation is payload_type or annotation is plan_type:
        return True
    origin = get_origin(annotation)
    if origin in (Union, types.UnionType):
        args = get_args(annotation)
        return bool(args) and all(arg in (payload_type, plan_type) for arg in args)
    return False


def _return_annotations_compatible(
    crm_method: object,
    crm_return: object,
    resource_return: object,
) -> bool:
    if crm_return == resource_return:
        return True
    payload_type = _payload_type()
    if payload_type is None:
        return False
    transfer = getattr(crm_method, '__cc_transfer__', None)
    if not isinstance(transfer, dict) or transfer.get('output') is None:
        return False
    if getattr(crm_method, '__cc_stream__', False):
        crm_origin = get_origin(crm_return)
        res_origin = get_origin(resource_return)
        if crm_origin not in (Iterator, Generator) or res_origin not in (Iterator, Generator):
            return False
        crm_args = get_args(crm_return)
        res_args = get_args(resource_return)
        if not crm_args or not res_args or crm_args[0] is not payload_type:
            return False
        return _is_fastdb_return_item(res_args[0])
    return crm_return is payload_type and _is_fastdb_return_item(resource_return)


def _type_hints(method: object, method_name: str, owner: str) -> dict[str, Any]:
    try:
        return get_type_hints(method, include_extras=True)
    except (NameError, TypeError) as exc:
        raise TypeError(
            f'{method_name} has unresolved or unsupported {owner} annotations: {exc}',
        ) from exc


def _normalize_annotation(annotation: object) -> object:
    if annotation is None:
        return type(None)
    return annotation


def _annotation_name(annotation: object) -> str:
    if annotation is None:
        return 'missing'
    name = getattr(annotation, '__name__', None)
    if isinstance(name, str):
        return name
    return str(annotation)
