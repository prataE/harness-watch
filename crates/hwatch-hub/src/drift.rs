use std::{collections::VecDeque, io};

/// Implementations check managed installation state and perform an idempotent repair.
/// Return true only when configuration was actually changed.
pub trait DriftRepairHook: Send + Sync {
    fn repair_if_needed(&self) -> io::Result<bool>;
}

/// Per installation. A tripped breaker stays open until the daemon restarts.
#[derive(Default)]
pub struct DriftController {
    repairs: VecDeque<u64>,
    tripped: bool,
}

impl DriftController {
    pub fn is_tripped(&self) -> bool {
        self.tripped
    }
    pub fn poll(&mut self, now_ms: u64, hook: &dyn DriftRepairHook) -> io::Result<bool> {
        if self.tripped || !hook.repair_if_needed()? {
            return Ok(false);
        }
        while self
            .repairs
            .front()
            .is_some_and(|t| now_ms.saturating_sub(*t) >= 60_000)
        {
            self.repairs.pop_front();
        }
        self.repairs.push_back(now_ms);
        if self.repairs.len() >= 3 {
            self.tripped = true;
            eprintln!(
                "hwatch: three repairs in 60 seconds, pausing automatic repair until restart"
            );
        }
        Ok(true)
    }
}
