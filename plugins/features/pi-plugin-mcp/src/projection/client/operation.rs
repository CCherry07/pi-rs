//! In-process request control across logical operations and transport epochs.
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Weak};

use pi_core::AbortSignal;

use crate::peer::McpRecoveryBudget;
use crate::supervisor::WeakMcpGenerationReadiness;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConnectionMode {
    #[default]
    Explicit,
    Supervised,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum OperationError {
    #[error("MCP request was cancelled")]
    Cancelled,
    #[error("MCP generation authority was retired")]
    AuthorityRetired,
    #[error("MCP transport was superseded before dispatch")]
    TransportSuperseded,
    #[error("MCP callable inventory changed; retry after the next idle boundary")]
    InventoryChanged,
    #[error("MCP connection is unavailable; retry after the next idle boundary")]
    ConnectionUnavailable,
}

/// One immutable transport epoch. It can only close, never be rearmed for a replacement.
#[derive(Default)]
pub(crate) struct DispatchGate(AtomicU8);

impl DispatchGate {
    pub(crate) fn supersede(&self) {
        let _ = self
            .0
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire);
    }

    pub(crate) fn retire(&self) {
        self.0.store(2, Ordering::Release);
    }

    fn check_completion(&self) -> Result<(), OperationError> {
        match self.0.load(Ordering::Acquire) {
            0 | 1 => Ok(()),
            _ => Err(OperationError::AuthorityRetired),
        }
    }

    pub(crate) fn check(&self) -> Result<(), OperationError> {
        match self.0.load(Ordering::Acquire) {
            0 => Ok(()),
            1 => Err(OperationError::TransportSuperseded),
            _ => Err(OperationError::AuthorityRetired),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LogicalOperation(Arc<OperationState>);

struct OperationState {
    recovery: McpRecoveryBudget,
    cancelled: AtomicBool,
    signal: AbortSignal,
    authority: Option<WeakMcpGenerationReadiness>,
    retirement: Option<AbortSignal>,
}

/// Only the application operation owns this guard; transport/auth clones cannot keep it alive.
pub(crate) struct OperationGuard(LogicalOperation);

impl OperationGuard {
    pub(crate) fn new(signal: AbortSignal, authority: Option<WeakMcpGenerationReadiness>) -> Self {
        let retirement = authority
            .as_ref()
            .and_then(WeakMcpGenerationReadiness::retirement_signal);
        Self(LogicalOperation(Arc::new(OperationState {
            retirement,
            recovery: McpRecoveryBudget::default(),
            cancelled: AtomicBool::new(false),
            signal,
            authority,
        })))
    }

    pub(crate) fn operation(&self) -> LogicalOperation {
        self.0.clone()
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.0.0.cancelled.store(true, Ordering::Release);
    }
}

impl LogicalOperation {
    pub(crate) async fn wait_retired(&self) {
        match &self.0.retirement {
            Some(signal) => signal.wait().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn check(&self) -> Result<(), OperationError> {
        if self.0.cancelled.load(Ordering::Acquire) || self.0.signal.is_aborted() {
            return Err(OperationError::Cancelled);
        }
        if self
            .0
            .authority
            .as_ref()
            .is_some_and(|authority| !authority.is_active())
        {
            return Err(OperationError::AuthorityRetired);
        }
        Ok(())
    }

    pub(crate) fn try_recover(&self) -> Result<bool, OperationError> {
        self.check()?;
        Ok(self.0.recovery.try_spend())
    }

    pub(crate) fn recovery_budget(&self) -> McpRecoveryBudget {
        self.0.recovery.clone()
    }
}

/// Every dispatch receives a fresh immutable attachment; pages and replacements share only
/// their logical operation. Neither a clone nor a token refresh can rearm its gate.
#[derive(Clone)]
pub(crate) struct RequestControl {
    operation: LogicalOperation,
    gate: Weak<DispatchGate>,
}

impl RequestControl {
    pub(crate) fn new(operation: LogicalOperation, gate: &Arc<DispatchGate>) -> Self {
        Self {
            operation,
            gate: Arc::downgrade(gate),
        }
    }

    pub(crate) fn check_dispatch(&self) -> Result<(), OperationError> {
        self.operation.check()?;
        self.gate
            .upgrade()
            .ok_or(OperationError::AuthorityRetired)?
            .check()
    }

    /// An admitted response may finish after ordinary expiry detached its transport.
    /// This never authorizes another dispatch or relaxes cancellation/authority retirement.
    pub(crate) fn check_completion(&self) -> Result<(), OperationError> {
        self.operation.check()?;
        self.gate
            .upgrade()
            .ok_or(OperationError::AuthorityRetired)?
            .check_completion()
    }

    #[cfg(test)]
    pub(crate) fn try_recover(&self) -> Result<bool, OperationError> {
        self.check_dispatch()?;
        self.operation.try_recover()
    }

    pub(crate) fn recovery_budget(&self) -> McpRecoveryBudget {
        self.operation.recovery_budget()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_allows_only_supersession_without_rearming_dispatch_or_recovery() {
        let (abort, signal) = pi_core::AbortHandle::new();
        let guard = OperationGuard::new(signal, None);
        let gate = Arc::new(DispatchGate::default());
        let control = RequestControl::new(guard.operation(), &gate);
        assert_eq!(control.check_completion(), Ok(()));
        gate.supersede();
        assert_eq!(control.check_completion(), Ok(()));
        assert_eq!(
            control.check_dispatch(),
            Err(OperationError::TransportSuperseded)
        );
        assert_eq!(
            control.try_recover(),
            Err(OperationError::TransportSuperseded)
        );
        assert!(
            guard.operation().try_recover().unwrap(),
            "completion does not spend allowance"
        );
        gate.retire();
        assert_eq!(
            control.check_completion(),
            Err(OperationError::AuthorityRetired)
        );
        drop(gate);
        assert_eq!(
            control.check_completion(),
            Err(OperationError::AuthorityRetired)
        );
        let gate = Arc::new(DispatchGate::default());
        let control = RequestControl::new(guard.operation(), &gate);
        gate.supersede();
        abort.abort();
        assert_eq!(control.check_completion(), Err(OperationError::Cancelled));
        let guard = OperationGuard::new(pi_core::AbortHandle::new().1, None);
        let control = RequestControl::new(guard.operation(), &gate);
        drop(guard);
        assert_eq!(control.check_completion(), Err(OperationError::Cancelled));
    }

    #[test]
    fn replacement_never_rearms_old_dispatch_and_operation_drop_cancels_every_clone() {
        let guard = OperationGuard::new(pi_core::AbortHandle::new().1, None);
        let old_gate = Arc::new(DispatchGate::default());
        let old = RequestControl::new(guard.operation(), &old_gate);
        assert!(old.try_recover().unwrap());
        old_gate.supersede();
        let next_gate = Arc::new(DispatchGate::default());
        let next = RequestControl::new(guard.operation(), &next_gate);
        assert_eq!(
            old.check_dispatch(),
            Err(OperationError::TransportSuperseded)
        );
        assert_eq!(next.try_recover(), Ok(false));
        next_gate.retire();
        assert_eq!(next.check_dispatch(), Err(OperationError::AuthorityRetired));
        drop(guard);
        assert_eq!(old.check_dispatch(), Err(OperationError::Cancelled));
    }
}
