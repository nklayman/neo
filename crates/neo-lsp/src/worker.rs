use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use neo_check::{
    CancelToken, CheckOptions, CheckedProgram, check_program_cancellable,
    check_program_with_options,
};
use neo_workspace::{LoadedProgram, ProjectConfig};

/// Background job submitted to [`CheckWorker`].
pub(crate) struct CheckJob {
    pub(crate) epoch: u64,
    pub(crate) key: PathBuf,
    pub(crate) config: ProjectConfig,
    pub(crate) program: LoadedProgram,
    pub(crate) check_options: CheckOptions,
    pub(crate) cancel: CancelToken,
}

/// Completed check result produced by [`CheckWorker`].
pub(crate) struct CheckOutput {
    pub(crate) epoch: u64,
    pub(crate) key: PathBuf,
    pub(crate) config: ProjectConfig,
    pub(crate) program: LoadedProgram,
    pub(crate) checked: Option<CheckedProgram>,
}

enum WorkerMode {
    Threaded {
        job_tx: Option<mpsc::Sender<CheckJob>>,
        res_rx: mpsc::Receiver<CheckOutput>,
        latest_epochs: Arc<Mutex<HashMap<PathBuf, u64>>>,
        active_tokens: Arc<Mutex<HashMap<PathBuf, CancelToken>>>,
        next_epoch: AtomicU64,
        handle: Option<JoinHandle<()>>,
    },
    Sync {
        results: VecDeque<CheckOutput>,
        next_epoch: u64,
    },
}

/// Checker worker supporting both threaded background execution (native LSP over stdio)
/// and synchronous single-threaded execution (in-memory sessions / WASM).
pub(crate) struct CheckWorker {
    mode: WorkerMode,
}

impl CheckWorker {
    pub(crate) fn spawn() -> Self {
        let (job_tx, job_rx) = mpsc::channel::<CheckJob>();
        let (res_tx, res_rx) = mpsc::channel::<CheckOutput>();
        let latest_epochs: Arc<Mutex<HashMap<PathBuf, u64>>> = Arc::new(Mutex::new(HashMap::new()));
        let active_tokens: Arc<Mutex<HashMap<PathBuf, CancelToken>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let worker_epochs = Arc::clone(&latest_epochs);

        let handle = thread::Builder::new()
            .name("neo-lsp-checker".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let is_current = !job.cancel.is_cancelled()
                        && worker_epochs
                            .lock()
                            .map(|m| m.get(&job.key).copied() == Some(job.epoch))
                            .unwrap_or(true);
                    let checked = if is_current {
                        check_program_cancellable(&job.program, &job.check_options, job.cancel)
                    } else {
                        None
                    };
                    if res_tx
                        .send(CheckOutput {
                            epoch: job.epoch,
                            key: job.key,
                            config: job.config,
                            program: job.program,
                            checked,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("spawn neo-lsp-checker worker thread");

        Self {
            mode: WorkerMode::Threaded {
                job_tx: Some(job_tx),
                res_rx,
                latest_epochs,
                active_tokens,
                next_epoch: AtomicU64::new(1),
                handle: Some(handle),
            },
        }
    }

    /// Creates a synchronous single-threaded worker that runs checks inline during [`Self::submit`]
    /// without spawning an OS thread (safe for `wasm32` and deterministic in-memory sessions).
    pub(crate) fn new_sync() -> Self {
        Self {
            mode: WorkerMode::Sync {
                results: VecDeque::new(),
                next_epoch: 1,
            },
        }
    }

    /// Submits a new check job for `key`, immediately cancelling any in-flight or queued check
    /// for the same file via its [`CancelToken`].
    pub(crate) fn submit(
        &mut self,
        key: PathBuf,
        config: ProjectConfig,
        program: LoadedProgram,
        check_options: CheckOptions,
    ) -> u64 {
        match &mut self.mode {
            WorkerMode::Threaded {
                job_tx,
                latest_epochs,
                active_tokens,
                next_epoch,
                ..
            } => {
                let epoch = next_epoch.fetch_add(1, Ordering::AcqRel);
                if let Ok(mut map) = latest_epochs.lock() {
                    map.insert(key.clone(), epoch);
                }
                let cancel = CancelToken::new();
                if let Ok(mut tokens) = active_tokens.lock()
                    && let Some(prev) = tokens.insert(key.clone(), cancel.clone())
                {
                    prev.cancel();
                }
                if let Some(tx) = job_tx {
                    let _ = tx.send(CheckJob {
                        epoch,
                        key,
                        config,
                        program,
                        check_options,
                        cancel,
                    });
                }
                epoch
            }
            WorkerMode::Sync {
                results,
                next_epoch,
            } => {
                let epoch = *next_epoch;
                *next_epoch += 1;
                results.retain(|out| out.key != key);
                let checked = Some(check_program_with_options(&program, &check_options));
                results.push_back(CheckOutput {
                    epoch,
                    key,
                    config,
                    program,
                    checked,
                });
                epoch
            }
        }
    }

    /// Immediately cancels any queued or in-flight check for `key` (e.g. on `didClose`).
    pub(crate) fn cancel_file(&mut self, key: &Path) {
        match &mut self.mode {
            WorkerMode::Threaded {
                latest_epochs,
                active_tokens,
                next_epoch,
                ..
            } => {
                let epoch = next_epoch.fetch_add(1, Ordering::AcqRel);
                if let Ok(mut map) = latest_epochs.lock() {
                    map.insert(key.to_path_buf(), epoch);
                }
                if let Ok(mut tokens) = active_tokens.lock()
                    && let Some(prev) = tokens.remove(key)
                {
                    prev.cancel();
                }
            }
            WorkerMode::Sync {
                results,
                next_epoch,
            } => {
                *next_epoch += 1;
                results.retain(|out| out.key != key);
            }
        }
    }

    pub(crate) fn try_recv(&mut self) -> Result<CheckOutput, mpsc::TryRecvError> {
        match &mut self.mode {
            WorkerMode::Threaded { res_rx, .. } => res_rx.try_recv(),
            WorkerMode::Sync { results, .. } => {
                results.pop_front().ok_or(mpsc::TryRecvError::Empty)
            }
        }
    }

    pub(crate) fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<CheckOutput, mpsc::RecvTimeoutError> {
        match &mut self.mode {
            WorkerMode::Threaded { res_rx, .. } => res_rx.recv_timeout(timeout),
            WorkerMode::Sync { results, .. } => {
                results.pop_front().ok_or(mpsc::RecvTimeoutError::Disconnected)
            }
        }
    }

    pub(crate) fn recv(&mut self) -> Result<CheckOutput, mpsc::RecvError> {
        match &mut self.mode {
            WorkerMode::Threaded { res_rx, .. } => res_rx.recv(),
            WorkerMode::Sync { results, .. } => results.pop_front().ok_or(mpsc::RecvError),
        }
    }
}

impl Drop for CheckWorker {
    fn drop(&mut self) {
        if let WorkerMode::Threaded {
            job_tx,
            active_tokens,
            handle,
            ..
        } = &mut self.mode
        {
            if let Ok(mut tokens) = active_tokens.lock() {
                for (_, tok) in tokens.drain() {
                    tok.cancel();
                }
            }
            job_tx.take();
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }
}
