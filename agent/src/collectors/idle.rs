//! Idle-time collector, backed by `user-idle` (IOKit `HIDIdleTime` on macOS,
//! `GetLastInputInfo` on Windows).

use super::{CollectError, IdleSource};

#[derive(Debug, Default)]
pub struct SystemIdleSource;

impl IdleSource for SystemIdleSource {
    fn idle_seconds(&mut self) -> Result<f64, CollectError> {
        user_idle::UserIdle::get_time()
            .map(|t| t.duration().as_secs_f64())
            .map_err(|e| CollectError::Idle(format!("{e:?}")))
    }
}

/// Fake for tests: returns a scripted sequence, then repeats the last value.
#[derive(Debug, Default)]
pub struct ScriptedIdleSource {
    pub script: std::collections::VecDeque<f64>,
    last: f64,
}

impl ScriptedIdleSource {
    pub fn new(script: impl IntoIterator<Item = f64>) -> Self {
        ScriptedIdleSource {
            script: script.into_iter().collect(),
            last: 0.0,
        }
    }
}

impl IdleSource for ScriptedIdleSource {
    fn idle_seconds(&mut self) -> Result<f64, CollectError> {
        if let Some(next) = self.script.pop_front() {
            self.last = next;
        }
        Ok(self.last)
    }
}
