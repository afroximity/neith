//! Time source of a `Core` (ADR 006). Production reads the system clock; tests and
//! the M2-08 simulation drive a shared virtual clock so schedules, quiet hours,
//! budgets and novelty windows are deterministic without sleeping.
use chrono::{DateTime, TimeDelta, Utc};
use std::sync::{Arc, Mutex};

/// A settable, advanceable instant. Clones share the same time, so a test keeps
/// one handle while `Core` owns another (also across a reopen).
#[derive(Debug, Clone)]
pub struct VirtualClock(Arc<Mutex<DateTime<Utc>>>);
impl VirtualClock {
    pub fn new(at: DateTime<Utc>) -> Self {
        Self(Arc::new(Mutex::new(at)))
    }
    pub fn now(&self) -> DateTime<Utc> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn set(&self, at: DateTime<Utc>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = at;
    }
    pub fn advance(&self, by: TimeDelta) {
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *t += by;
    }
}

#[derive(Debug, Clone)]
pub enum Clock {
    /// `Utc::now()` plus an offset; the offset is zero in production.
    System(TimeDelta),
    Virtual(VirtualClock),
}
impl Default for Clock {
    fn default() -> Self {
        Self::System(TimeDelta::zero())
    }
}
impl Clock {
    pub fn now(&self) -> DateTime<Utc> {
        match self {
            Self::System(offset) => Utc::now() + *offset,
            Self::Virtual(v) => v.now(),
        }
    }
}
impl From<VirtualClock> for Clock {
    fn from(v: VirtualClock) -> Self {
        Self::Virtual(v)
    }
}
