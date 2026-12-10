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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use pi_plugin::AbortHandle;

    use super::*;

    #[tokio::test]
    async fn supervisor_restarts_transient_worker_exit_with_backoff_but_stops_on_fatal_storage_code()
     {
        // Verify exact default exponential backoff schedule: 1s, 2s, 4s, 8s, 16s, 30s (capped at 30s).
        let default_opts = SupervisorOptions::default();
        let default_schedule: Vec<u64> = (1..=7)
            .map(|n| default_opts.backoff_for_failure(n).as_secs())
            .collect();
        assert_eq!(default_schedule, vec![1, 2, 4, 8, 16, 30, 30]);

        // Run fast deterministic supervision (`base = 1ms`, `max = 30ms`):
        // Attempts 1..=6 exit transiently (`1, 2, 4, 8, 16, 30ms`), Attempt 7 exits with `EXIT_FATAL_STORAGE` (78)
        // and MUST stop immediately without scheduling a 7th backoff or an 8th attempt!
        let observed_backoffs_ms = Arc::new(Mutex::new(Vec::new()));
        let attempts = Arc::new(Mutex::new(Vec::new()));

        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(1), Duration::from_millis(30))
            .with_healthy_reset_window(Duration::from_secs(10))
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs_ms);
                move |consecutive, delay| {
                    sink.lock()
                        .unwrap()
                        .push((consecutive, delay.as_millis() as u64));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        let err = run_supervisor_with_options(opts, signal, {
            let attempts = Arc::clone(&attempts);
            move |attempt| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.lock().unwrap().push(attempt);
                    if attempt <= 6 {
                        WorkerExit::from_exit_code(1, Some(format!("transient crash #{attempt}")))
                    } else {
                        WorkerExit::from_exit_code(
                            EXIT_FATAL_STORAGE,
                            Some("SQLite state.db corrupt".to_owned()),
                        )
                    }
                }
            }
        })
        .await
        .expect_err("fatal storage code must terminate supervisor with FatalStorage");

        assert!(
            err.is_fatal_storage(),
            "expected FatalStorage error, got: {err:?}"
        );
        assert_eq!(*attempts.lock().unwrap(), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            *observed_backoffs_ms.lock().unwrap(),
            vec![(1, 1), (2, 2), (3, 4), (4, 8), (5, 16), (6, 30)],
            "supervisor must apply exponential backoff 1,2,4,8,16,30 and stop immediately on fatal storage"
        );
    }

    #[tokio::test]
    async fn supervisor_resets_backoff_after_healthy_window_and_stops_on_clean_or_already_running()
    {
        let observed_backoffs_ms = Arc::new(Mutex::new(Vec::new()));
        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(2), Duration::from_millis(30))
            .with_healthy_reset_window(Duration::from_millis(15))
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs_ms);
                move |consecutive, delay| {
                    sink.lock()
                        .unwrap()
                        .push((consecutive, delay.as_millis() as u64));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        run_supervisor_with_options(opts, signal, |attempt| async move {
            match attempt {
                1 => WorkerExit::from_result(Err(DaemonError::TransientStorage("err-1".into()))),
                2 => WorkerExit::from_result(Err(DaemonError::TransientStorage("err-2".into()))),
                3 => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    WorkerExit::from_result(Err(DaemonError::TransientStorage(
                        "err-after-healthy".into(),
                    )))
                }
                _ => WorkerExit::CleanShutdown,
            }
        })
        .await
        .expect("clean shutdown on attempt 4 must return Ok(())");

        assert_eq!(
            *observed_backoffs_ms.lock().unwrap(),
            vec![(1, 2), (2, 4), (1, 2)],
            "healthy run >= healthy_reset_window must reset consecutive backoff to base"
        );

        let already_err = run_supervisor(|_attempt| async move {
            WorkerExit::from_result(Err(DaemonError::AlreadyRunning {
                lock_path: PathBuf::from("/tmp/daemon.lock"),
            }))
        })
        .await
        .expect_err("AlreadyRunning must stop immediately without restarting");
        assert!(already_err.is_already_running());
    }

    #[tokio::test]
    async fn supervisor_stops_immediately_without_retrying_on_invalid_input() {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let observed_backoffs = Arc::new(Mutex::new(Vec::new()));
        let opts = SupervisorOptions::default()
            .with_backoff(Duration::from_millis(1), Duration::from_millis(30))
            .with_max_restarts(5)
            .with_backoff_observer({
                let sink = Arc::clone(&observed_backoffs);
                move |consecutive, delay| {
                    sink.lock().unwrap().push((consecutive, delay));
                }
            });

        let (_abort, signal) = AbortHandle::new();
        let err = run_supervisor_with_options(opts, signal, {
            let attempts = Arc::clone(&attempts);
            move |attempt| {
                let attempts = Arc::clone(&attempts);
                async move {
                    attempts.lock().unwrap().push(attempt);
                    WorkerExit::from_result(Err(DaemonError::InvalidInput(
                        "native plugin uses ABI 44; host requires ABI 45".to_owned(),
                    )))
                }
            }
        })
        .await
        .expect_err("InvalidInput must terminate supervisor immediately");

        assert!(
            matches!(err, DaemonError::InvalidInput(ref msg) if msg.contains("ABI 45")),
            "expected InvalidInput error, got: {err:?}"
        );
        assert_eq!(
            *attempts.lock().unwrap(),
            vec![1],
            "InvalidInput must fail fast on attempt 1 without retry loop"
        );
        assert!(
            observed_backoffs.lock().unwrap().is_empty(),
            "InvalidInput must never schedule backoff retries"
        );
    }
}
