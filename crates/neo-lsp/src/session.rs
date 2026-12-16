use std::io::Cursor;
use std::panic::AssertUnwindSafe;
use std::path::Path;

use lsp_server::Message;
use neo_workspace::{MemorySourceProvider, normalize_lexical_path};

use crate::server::LspServer;
use crate::transport::{extract_panic_message, read_lsp_payload};
use crate::uri::path_to_uri;
use crate::worker::CheckWorker;

/// In-memory, single-threaded LSP session suitable for WASM playgrounds and direct testing.
pub struct LspSession {
    server: LspServer<Vec<u8>, MemorySourceProvider>,
}

impl Default for LspSession {
    fn default() -> Self {
        Self::new()
    }
}

impl LspSession {
    /// Creates a new in-memory LSP session backed by [`MemorySourceProvider`] and a synchronous
    /// checker worker (no OS threads, no physical filesystem access).
    pub fn new() -> Self {
        Self {
            server: LspServer::with_provider(
                Vec::new(),
                MemorySourceProvider::new(),
                CheckWorker::new_sync(),
                false,
            ),
        }
    }

    /// Inserts or replaces a virtual file in the in-memory provider and invalidates caches.
    pub fn set_virtual_file(&mut self, path: impl AsRef<Path>, content: impl Into<String>) {
        let norm = normalize_lexical_path(path.as_ref());
        let text = content.into();
        self.server.provider.base_mut().insert(&norm, text.clone());
        let key = self.server.canonical_key(&norm);
        for affected in self.server.workspace.affected_files(&key) {
            self.server.cached_checks.remove(&affected);
        }
        self.server.workspace.invalidate(&key);
        self.server.cached_checks.remove(&key);
        if !self.server.open_docs.contains_key(&key) {
            self.server
                .workspace_index
                .upsert_file(key, path_to_uri(&norm), &text);
        }
    }

    /// Removes a virtual file from the in-memory provider and invalidates caches.
    pub fn remove_virtual_file(&mut self, path: impl AsRef<Path>) {
        let norm = normalize_lexical_path(path.as_ref());
        let key = self.server.canonical_key(&norm);
        for affected in self.server.workspace.affected_files(&key) {
            self.server.cached_checks.remove(&affected);
        }
        self.server.provider.base_mut().remove(&norm);
        if let Some(fid) = self.server.workspace.source_db().file_id_for_path(&key) {
            self.server.live_spans.remove_file(fid);
        }
        self.server.workspace.invalidate(&key);
        self.server.cached_checks.remove(&key);
        if !self.server.open_docs.contains_key(&key) {
            self.server.workspace_index.remove_file(&key);
        }
    }

    /// Dispatches a single raw JSON-RPC 2.0 LSP message and returns all outgoing JSON-RPC payload
    /// strings (responses, server requests, and `textDocument/publishDiagnostics` notifications).
    pub fn handle_json_rpc(&mut self, msg_json: &str) -> Result<Vec<String>, String> {
        let msg: Message = serde_json::from_str(msg_json)
            .map_err(|err| format!("invalid JSON-RPC message: {err}"))?;

        self.server.writer.clear();

        let dispatch = std::panic::catch_unwind(AssertUnwindSafe(|| -> std::io::Result<()> {
            self.server.handle_message(msg)?;
            self.server.drain_completed_checks()?;
            Ok(())
        }));

        match dispatch {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(format!("LSP I/O error: {err}")),
            Err(payload) => {
                let panic_msg = extract_panic_message(payload);
                return Err(format!("internal LSP panic: {panic_msg}"));
            }
        }

        let mut cursor = Cursor::new(self.server.writer.as_slice());
        let mut outgoing = Vec::new();
        while let Some(payload) = read_lsp_payload(&mut cursor)
            .map_err(|err| format!("failed to decode outgoing LSP frame: {err}"))?
        {
            let text = String::from_utf8(payload)
                .map_err(|err| format!("outgoing LSP frame is not valid UTF-8: {err}"))?;
            outgoing.push(text);
        }

        Ok(outgoing)
    }
}
