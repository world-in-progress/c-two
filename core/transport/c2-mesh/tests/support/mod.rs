use c2_config::DomainLimits;
use c2_mem::DomainBudget;

pub fn memory_only_budget(bytes: u64) -> DomainBudget {
    DomainBudget::from_limits(&DomainLimits {
        memory_budget_bytes: bytes,
        file_spill_budget_bytes: 0,
        max_outstanding_calls: u64::MAX,
    })
}
