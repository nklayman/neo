use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use neo_check::{CancelToken, CheckOptions, CheckedProgram, check_program_cancellable};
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

/// Dedicated background checker worker thread with per-file epoch superseding and mid-solve
/// `Z3_interrupt` cancellation.
///
/// Offloads Z3-backed checking off the LSP JSON-RPC dispatch thread so edits immediately interrupt
/// stale in-flight Z3 queries and requests can honor `$/cancelRequest`.
pub(crate) struct CheckWorker {
    job_tx: Option<mpsc::Sender<CheckJob>>,
    res_rx: mpsc::Receiver<CheckOutput>,
    latest_epochs: Arc<Mutex<HashMap<PathBuf, u64>>>,
    active_tokens: Arc<Mutex<HashMap<PathBuf, CancelToken>>>,
    next_epoch: AtomicU64,
    handle: Option<JoinHandle<()>>,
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
            job_tx: Some(job_tx),
            res_rx,
            latest_epochs,
            active_tokens,
            next_epoch: AtomicU64::new(1),
            handle: Some(handle),
        }
    }

    /// Submits a new check job for `key`, immediately cancelling any in-flight or queued check
    /// for the same file via its [`CancelToken`].
    pub(crate) fn submit(
        &self,
        key: PathBuf,
        config: ProjectConfig,
        program: LoadedProgram,
        check_options: CheckOptions,
    ) -> u64 {
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.latest_epochs.lock() {
            map.insert(key.clone(), epoch);
        }
        let cancel = CancelToken::new();
        if let Ok(mut tokens) = self.active_tokens.lock()
            && let Some(prev) = tokens.insert(key.clone(), cancel.clone())
        {
            prev.cancel();
        }
        if let Some(ref tx) = self.job_tx {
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

    /// Immediately cancels any queued or in-flight check for `key` (e.g. on `didClose`).
    pub(crate) fn cancel_file(&self, key: &Path) {
        let epoch = self.next_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut map) = self.latest_epochs.lock() {
            map.insert(key.to_path_buf(), epoch);
        }
        if let Ok(mut tokens) = self.active_tokens.lock()
            && let Some(prev) = tokens.remove(key)
        {
            prev.cancel();
        }
    }

    pub(crate) fn try_recv(&self) -> Result<CheckOutput, mpsc::TryRecvError> {
        self.res_rx.try_recv()
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<CheckOutput, mpsc::RecvTimeoutError> {
        self.res_rx.recv_timeout(timeout)
    }

    pub(crate) fn recv(&self) -> Result<CheckOutput, mpsc::RecvError> {
        self.res_rx.recv()
    }
}

impl Drop for CheckWorker {
    fn drop(&mut self) {
        if let Ok(mut tokens) = self.active_tokens.lock() {
            for (_, tok) in tokens.drain() {
                tok.cancel();
            }
        }
        self.job_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
