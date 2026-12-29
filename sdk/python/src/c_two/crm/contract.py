"""CRM contract helpers shared by registration and connect paths."""
from __future__ import annotations

from dataclasses import dataclass

from .meta import get_shutdown_method
from .methods import _rpc_method_names
from .topic import TopicInfo, topic_members


@dataclass(frozen=True)
class _CRMDefinition:
    crm_class: type
    identity: tuple[str, str, str]
    methods: list[str]
    shutdown_method: str | None
    topics: dict[str, TopicInfo]

    @classmethod
    def from_class(
        cls, crm_class: type, methods: list[str] | None = None,
    ) -> _CRMDefinition:
        identity = crm_contract_identity(crm_class)
        shutdown_method = get_shutdown_method(crm_class)
        return cls(
            crm_class, identity,
            _rpc_method_names(crm_class, shutdown_method) if methods is None else list(methods),
            shutdown_method, topic_members(crm_class),
        )


@dataclass(frozen=True)
class CRMContract:
    crm_ns: str
    crm_name: str
    crm_ver: str
    abi_hash: str
    signature_hash: str

    def native_args(self) -> tuple[str, str, str, str, str]:
        return (
            self.crm_ns,
            self.crm_name,
            self.crm_ver,
            self.abi_hash,
            self.signature_hash,
        )


def crm_contract_identity(crm_class: type) -> tuple[str, str, str]:
    crm_ns = getattr(crm_class, '__cc_namespace__', '')
    crm_name = getattr(crm_class, '__cc_name__', '')
    crm_ver = getattr(crm_class, '__cc_version__', '')
    if crm_ns and crm_name and crm_ver:
        return crm_ns, crm_name, crm_ver
    raise ValueError(
        f'{crm_class.__name__} is not a valid CRM contract class '
        '(decorate it with @cc.crm).',
    )


def crm_contract(crm_class: type) -> CRMContract:
    from .descriptor import _build_contract_fingerprints

    definition = _CRMDefinition.from_class(crm_class)
    return CRMContract(*definition.identity, *_build_contract_fingerprints(definition))
