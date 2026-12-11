use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pi_plugin::{AbortHandle, AbortSignal};

use crate::DaemonError;

/// Unrecoverable fatal storage process exit code (`EX_CONFIG` = 78).
///
/// When a supervised worker exits with [`EXIT_FATAL_STORAGE`] or [`DaemonError::FatalStorage`],
/// [`run_supervisor`] halts immediately without retrying.
pub const EXIT_FATAL_STORAGE: i32 = 78;

/// Process exit code indicating another live daemon already holds `daemon.lock`.
pub const EXIT_ALREADY_RUNNING: i32 = 75;

/// Process exit code indicating `<agent_dir>` or `<agent_dir>/daemon` failed `0700`/`0600` security checks.
pub const EXIT_INSECURE_PATH: i32 = 77;

/// Process exit code indicating deterministic invalid daemon configuration, plugin ABI mismatch,
/// or startup input error (`EX_USAGE` = 64).
///
/// [`run_supervisor`] halts immediately without retrying on [`WorkerExit::InvalidInput`].
pub const EXIT_INVALID_INPUT: i32 = 64;

/// Default healthy uptime threshold (`60s`) after which consecutive crash backoff resets to `1s`.
pub const DEFAULT_HEALTHY_RESET_WINDOW: Duration = Duration::from_secs(60);

type BackoffObserver = Arc<dyn Fn(usize, Duration) + Send + Sync>;

/// Exponential backoff and health-window configuration for [`run_supervisor_with_options`].
#[derive(Clone)]
pub struct SupervisorOptions {
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub healthy_reset_window: Duration,
    pub max_restarts: Option<usize>,
    pub on_backoff: Option<BackoffObserver>,
}

impl std::fmt::Debug for SupervisorOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SupervisorOptions")
            .field("base_backoff", &self.base_backoff)
            .field("max_backoff", &self.max_backoff)
            .field("healthy_reset_window", &self.healthy_reset_window)
            .field("max_restarts", &self.max_restarts)
            .finish_non_exhaustive()
    }
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            healthy_reset_window: DEFAULT_HEALTHY_RESET_WINDOW,
            max_restarts: None,
            on_backoff: None,
        }
    }
}

impl SupervisorOptions {
    pub fn with_backoff(mut self, base_backoff: Duration, max_backoff: Duration) -> Self {
        self.base_backoff = base_backoff;
        self.max_backoff = max_backoff.max(base_backoff);
        self
    }

    pub fn with_healthy_reset_window(mut self, window: Duration) -> Self {
        self.healthy_reset_window = window;
        self
    }

    pub fn with_max_restarts(mut self, max_restarts: usize) -> Self {
        self.max_restarts = Some(max_restarts);
        self
    }

    pub fn with_backoff_observer(
        mut self,
        observer: impl Fn(usize, Duration) + Send + Sync + 'static,
    ) -> Self {
        self.on_backoff = Some(Arc::new(observer));
        self
    }

    /// Computes exponential backoff `1s, 2s, 4s, 8s, 16s, 30s` (capped at `max_backoff`).
    pub fn backoff_for_failure(&self, consecutive_failures: usize) -> Duration {
        let shift = consecutive_failures.saturating_sub(1).min(20);
        let factor = 1_u32
            .checked_shl(u32::try_from(shift).unwrap_or(20))
            .unwrap_or(u32::MAX);
        self.base_backoff
            .saturating_mul(factor)
            .min(self.max_backoff)
    }
}

/// Classification of a single supervised daemon worker attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerExit {
    CleanShutdown,
    TransientFailure {
        reason: String,
        exit_code: Option<i32>,
    },
    FatalStorage {
        reason: String,
    },
    AlreadyRunning {
        lock_path: PathBuf,
    },
    InsecurePath {
        reason: String,
    },
    InvalidInput {
        reason: String,
    },
}

impl WorkerExit {
    pub fn from_result(result: Result<(), DaemonError>) -> Self {
        match result {
            Ok(()) => Self::CleanShutdown,
            Err(DaemonError::FatalStorage(reason)) => Self::FatalStorage { reason },
            Err(DaemonError::AlreadyRunning { lock_path }) => Self::AlreadyRunning { lock_path },
            Err(DaemonError::InsecurePath(reason)) => Self::InsecurePath { reason },
            Err(DaemonError::InvalidInput(reason)) => Self::InvalidInput { reason },
            Err(other) => Self::TransientFailure {
                reason: other.to_string(),
                exit_code: None,
            },
        }
    }

    pub fn from_exit_code(code: i32, detail: Option<String>) -> Self {
        match code {
            0 => Self::CleanShutdown,
            EXIT_FATAL_STORAGE => Self::FatalStorage {
                reason: detail.unwrap_or_else(|| {
                    format!("worker exited with fatal storage code {EXIT_FATAL_STORAGE}")
                }),
            },
            EXIT_ALREADY_RUNNING => Self::AlreadyRunning {
                lock_path: PathBuf::from(detail.unwrap_or_else(|| "daemon.lock".to_owned())),
            },
            EXIT_INSECURE_PATH => Self::InsecurePath {
                reason: detail.unwrap_or_else(|| {
                    format!("worker exited with insecure path code {EXIT_INSECURE_PATH}")
                }),
            },
            EXIT_INVALID_INPUT => Self::InvalidInput {
                reason: detail.unwrap_or_else(|| {
                    format!("worker exited with invalid input code {EXIT_INVALID_INPUT}")
                }),
            },
            other => Self::TransientFailure {
                reason: detail.unwrap_or_else(|| format!("worker exited with code {other}")),
                exit_code: Some(other),
            },
        }
    }
}

/// Maps a [`DaemonError`] to its deterministic process exit code for supervisor classification.
pub fn exit_code_for_daemon_error(error: &DaemonError) -> i32 {
    match error {
        DaemonError::FatalStorage(_) => EXIT_FATAL_STORAGE,
        DaemonError::AlreadyRunning { .. } => EXIT_ALREADY_RUNNING,
        DaemonError::InsecurePath(_) => EXIT_INSECURE_PATH,
        DaemonError::InvalidInput(_) => EXIT_INVALID_INPUT,
        DaemonError::TransientStorage(_) | DaemonError::Io(_) => 1,
    }
}

/// Supervises `worker` with default `1s..=30s` exponential backoff.
pub async fn run_supervisor<F, Fut>(worker: F) -> Result<(), DaemonError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = WorkerExit>,
{
    run_supervisor_with_options(SupervisorOptions::default(), AbortHandle::new().1, worker).await
}

/// Supervises `worker` with custom [`SupervisorOptions`] and cancellation signal.
pub async fn run_supervisor_with_options<F, Fut>(
    options: SupervisorOptions,
    cancel: AbortSignal,
    mut worker: F,
) -> Result<(), DaemonError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = WorkerExit>,
{
    let mut attempt = 0_usize;
    let mut consecutive_failures = 0_usize;

    loop {
        if cancel.is_aborted() {
            return Ok(());
        }

        attempt = attempt.saturating_add(1);
        let started_at = Instant::now();
        let exit = worker(attempt).await;

        match exit {
            WorkerExit::CleanShutdown => return Ok(()),
            WorkerExit::FatalStorage { reason } => {
                return Err(DaemonError::FatalStorage(reason));
            }
            WorkerExit::AlreadyRunning { lock_path } => {
                return Err(DaemonError::AlreadyRunning { lock_path });
            }
            WorkerExit::InsecurePath { reason } => {
                return Err(DaemonError::InsecurePath(reason));
            }
            WorkerExit::InvalidInput { reason } => {
                return Err(DaemonError::InvalidInput(reason));
            }
            WorkerExit::TransientFailure { reason, .. } => {
                if started_at.elapsed() >= options.healthy_reset_window {
                    consecutive_failures = 0;
                }
                consecutive_failures = consecutive_failures.saturating_add(1);
                if options
                    .max_restarts
                    .is_some_and(|limit| consecutive_failures > limit)
                {
                    return Err(DaemonError::TransientStorage(reason));
                }

                let delay = options.backoff_for_failure(consecutive_failures);
                if let Some(ref observer) = options.on_backoff {
                    observer(consecutive_failures, delay);
                }

                tokio::select! {
                    () = cancel.wait() => return Ok(()),
                    () = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}
