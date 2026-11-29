use std::fmt::{Debug, Formatter};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{JsonError, JsonErrorKind};

const DEFAULT_WORK_MULTIPLIER: u64 = 16;
const DEFAULT_WORK_RESERVE: u64 = 1024 * 1024;

/// Named resource policy for one JSON-owning boundary.
///
/// A policy deliberately contains no semantic nesting limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonPolicy {
    /// Stable policy name included in resource errors.
    pub name: &'static str,
    /// Maximum admitted input bytes.
    pub max_input_bytes: u64,
    /// Maximum emitted output bytes.
    pub max_output_bytes: u64,
    /// Maximum deterministic work units.
    pub max_work_units: u64,
    /// Maximum cooperative elapsed time.
    pub max_elapsed: Duration,
}

impl JsonPolicy {
    /// Creates a named policy with the standard checked work ceiling.
    pub const fn new(
        name: &'static str,
        max_input_bytes: u64,
        max_output_bytes: u64,
        max_elapsed: Duration,
    ) -> Self {
        let input_and_output = match max_input_bytes.checked_add(max_output_bytes) {
            Some(value) => value,
            None => panic!("JSON policy byte limits overflow"),
        };
        let proportional = match input_and_output.checked_mul(DEFAULT_WORK_MULTIPLIER) {
            Some(value) => value,
            None => panic!("JSON policy work multiplier overflows"),
        };
        let max_work_units = match proportional.checked_add(DEFAULT_WORK_RESERVE) {
            Some(value) => value,
            None => panic!("JSON policy work reserve overflows"),
        };
        Self {
            name,
            max_input_bytes,
            max_output_bytes,
            max_work_units,
            max_elapsed,
        }
    }

    /// Overrides the standard work ceiling for an owning boundary or reduced-policy test.
    pub const fn with_max_work_units(mut self, max_work_units: u64) -> Self {
        self.max_work_units = max_work_units;
        self
    }
}

type Clock = dyn Fn() -> Instant + Send + Sync;

/// Operation-local JSON resource accounting.
pub struct JsonBudget {
    policy: &'static JsonPolicy,
    deadline: Instant,
    input_used: u64,
    output_used: u64,
    work_used: u64,
    clock: Arc<Clock>,
}

impl Debug for JsonBudget {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsonBudget")
            .field("policy", &self.policy.name)
            .field("deadline", &self.deadline)
            .field("input_used", &self.input_used)
            .field("output_used", &self.output_used)
            .field("work_used", &self.work_used)
            .finish_non_exhaustive()
    }
}

impl JsonBudget {
    /// Starts accounting under `policy`, bounded by the earlier inherited deadline when present.
    pub fn start(
        policy: &'static JsonPolicy,
        inherited_deadline: Option<Instant>,
    ) -> Result<Self, JsonError> {
        Self::start_with_clock(policy, inherited_deadline, Instant::now)
    }

    /// Starts accounting with an injected monotonic clock.
    ///
    /// This seam exists for deterministic resource-policy tests. Product callers should use
    /// [`JsonBudget::start`].
    #[doc(hidden)]
    pub fn start_with_clock<F>(
        policy: &'static JsonPolicy,
        inherited_deadline: Option<Instant>,
        clock: F,
    ) -> Result<Self, JsonError>
    where
        F: Fn() -> Instant + Send + Sync + 'static,
    {
        let clock: Arc<Clock> = Arc::new(clock);
        let now = clock();
        let policy_deadline = now
            .checked_add(policy.max_elapsed)
            .expect("JsonPolicy max_elapsed must fit the monotonic clock");
        let deadline =
            inherited_deadline.map_or(policy_deadline, |inherited| inherited.min(policy_deadline));
        if now >= deadline {
            return Err(JsonError::new(
                JsonErrorKind::DeadlineExceeded {
                    policy: policy.name,
                },
                None,
            ));
        }
        Ok(Self {
            policy,
            deadline,
            input_used: 0,
            output_used: 0,
            work_used: 0,
            clock,
        })
    }

    /// Returns the selected operation deadline.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Returns charged input bytes.
    pub fn input_used(&self) -> u64 {
        self.input_used
    }

    /// Returns charged output bytes.
    pub fn output_used(&self) -> u64 {
        self.output_used
    }

    /// Returns charged deterministic work units.
    pub fn work_used(&self) -> u64 {
        self.work_used
    }

    pub(crate) fn admit_input(&mut self, amount: u64) -> Result<(), JsonError> {
        let next = self
            .input_used
            .checked_add(amount)
            .ok_or_else(|| self.input_limit_error())?;
        if next > self.policy.max_input_bytes {
            return Err(self.input_limit_error());
        }
        self.input_used = next;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn admit_output(&mut self, amount: u64) -> Result<(), JsonError> {
        let next = self
            .output_used
            .checked_add(amount)
            .ok_or_else(|| self.output_limit_error())?;
        if next > self.policy.max_output_bytes {
            return Err(self.output_limit_error());
        }
        self.output_used = next;
        Ok(())
    }

    /// Charges deterministic work performed by the owning boundary outside the
    /// foundation's built-in parser, cursor, editor, and writer operations.
    pub fn charge_work(&mut self, amount: u64) -> Result<(), JsonError> {
        let next = self
            .work_used
            .checked_add(amount)
            .ok_or_else(|| self.work_limit_error())?;
        if next > self.policy.max_work_units {
            return Err(self.work_limit_error());
        }
        self.work_used = next;
        Ok(())
    }

    /// Cooperatively checks the selected operation deadline.
    ///
    /// External proportional loops must call this at least once per 4 KiB of work.
    pub fn checkpoint(&self) -> Result<(), JsonError> {
        if (self.clock)() >= self.deadline {
            Err(JsonError::new(
                JsonErrorKind::DeadlineExceeded {
                    policy: self.policy.name,
                },
                None,
            ))
        } else {
            Ok(())
        }
    }

    fn input_limit_error(&self) -> JsonError {
        JsonError::new(
            JsonErrorKind::InputLimitExceeded {
                policy: self.policy.name,
                limit: self.policy.max_input_bytes,
            },
            None,
        )
    }

    fn output_limit_error(&self) -> JsonError {
        JsonError::new(
            JsonErrorKind::OutputLimitExceeded {
                policy: self.policy.name,
                limit: self.policy.max_output_bytes,
            },
            None,
        )
    }

    fn work_limit_error(&self) -> JsonError {
        JsonError::new(
            JsonErrorKind::WorkLimitExceeded {
                policy: self.policy.name,
                limit: self.policy.max_work_units,
            },
            None,
        )
    }
}
