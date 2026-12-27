//! Standards-compliant Model Context Protocol (MCP `2024-11-05` & `2025-03-26`)
//! stdio newline-delimited JSON-RPC 2.0 server backed by [`ToolEngine`].

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use chem_model::SceneGraph;
use reqwest::redirect::Policy;
use serde_json::{Value, json};

use crate::config::{
    LiveBridgeInfo, discover_live_bridge, is_process_alive, validate_loopback_bridge_url,
};
use crate::error::AiError;
use crate::nmr_assist::{LiveNmrSnapshot, fulmer_solvents_json};
use crate::tools::{
    ToolContext, ToolEngine, fetch_live_compounds, fetch_live_nmr, fetch_live_scene,
    fetch_live_selection, fetch_live_spectra_summary, fetch_live_study,
    format_atom_topology_table, parse_live_study_warnings, redact_active_study_host_paths,
    resolve_live_bridge_info, switch_live_compound,
};

/// Supported MCP protocol revisions (newest preferred).
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];

/// Maximum accepted JSON-RPC stdio line size (16 MiB) to protect against OOM DoS.
pub const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of tracked cancelled request IDs (protects against OOM DoS).
pub(crate) const MAX_CANCELLED_IDS: usize = 4_096;

/// Maximum byte length accepted for a tracked cancelled request ID key.
pub(crate) const MAX_CANCELLED_ID_BYTES: usize = 256;

/// Bounded cancellation tracker that tracks active in-flight worker request IDs and caps
/// stored cancelled IDs at [`MAX_CANCELLED_IDS`] entries / [`MAX_CANCELLED_ID_BYTES`] bytes
/// per ID with FIFO eviction.
#[derive(Debug, Default)]
pub(crate) struct CancellationTracker {
    in_flight_ids: HashSet<String>,
    cancelled_set: HashSet<String>,
    cancelled_order: VecDeque<String>,
}

impl CancellationTracker {
    pub(crate) fn mark_in_flight(&mut self, key: String) {
        if key.len() <= MAX_CANCELLED_ID_BYTES {
            self.in_flight_ids.insert(key);
        }
    }

    pub(crate) fn finish_in_flight(&mut self, key: &str) {
        self.in_flight_ids.remove(key);
        self.cancelled_set.remove(key);
    }

    /// Records a cancellation for `key` only when it matches an active in-flight worker
    /// request and fits within [`MAX_CANCELLED_ID_BYTES`], enforcing FIFO eviction at
    /// [`MAX_CANCELLED_IDS`].
    pub(crate) fn record_cancel(&mut self, key: String) -> bool {
        if key.len() > MAX_CANCELLED_ID_BYTES || !self.in_flight_ids.contains(&key) {
            return false;
        }
        if self.cancelled_set.contains(&key) {
            return true;
        }
        while self.cancelled_set.len() >= MAX_CANCELLED_IDS {
            let Some(oldest) = self.cancelled_order.pop_front() else {
                break;
            };
            self.cancelled_set.remove(&oldest);
        }
        self.cancelled_order.push_back(key.clone());
        self.cancelled_set.insert(key);
        if self.cancelled_order.len() > MAX_CANCELLED_IDS * 2 {
            self.cancelled_order
                .retain(|k| self.cancelled_set.contains(k));
        }
        true
    }

    pub(crate) fn take_cancelled(&mut self, key: &str) -> bool {
        self.cancelled_set.remove(key)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn cancelled_len(&self) -> usize {
        self.cancelled_set.len()
    }
}

/// Stateful MCP stdio server exposing BondSmith tools, resources, and prompts.
pub struct McpServer {
    engine: ToolEngine,
    ctx: ToolContext,
    http: reqwest::blocking::Client,
    protocol_version: String,
    initialized: Arc<AtomicBool>,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("protocol_version", &self.protocol_version)
            .field("initialized", &self.initialized.load(Ordering::Relaxed))
            .field("ctx", &self.ctx)
            .finish_non_exhaustive()
    }
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new(ToolContext::new())
    }
}

impl McpServer {
    #[must_use]
    pub fn new(ctx: ToolContext) -> Self {
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .expect("blocking reqwest client");
        Self {
            engine: ToolEngine::new(),
            ctx,
            http,
            protocol_version: SUPPORTED_PROTOCOL_VERSIONS[0].to_owned(),
            initialized: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn context(&self) -> &ToolContext {
        &self.ctx
    }

    #[must_use]
    pub fn context_mut(&mut self) -> &mut ToolContext {
        &mut self.ctx
    }

    /// Fetches `GET /api/study` from the discovered live desktop instance (1.5s timeout, PID-verified)
    /// and hydrates any optional `"warnings"` array into `self.ctx.live_warnings`.
    #[must_use]
    pub fn fetch_live_study(&mut self) -> Option<Value> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        let study = fetch_live_study(&bridge)?;
        self.ctx.live_warnings = parse_live_study_warnings(&study);
        Some(study)
    }

    /// Fetches `GET /api/scene` from the discovered live desktop instance.
    #[must_use]
    pub fn fetch_live_scene(&mut self) -> Option<SceneGraph> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        fetch_live_scene(&bridge)
    }

    /// Fetches `GET /api/selection` from the discovered live desktop instance.
    #[must_use]
    pub fn fetch_live_selection(&mut self) -> Option<Vec<String>> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        fetch_live_selection(&bridge)
    }

    /// Fetches `GET /api/nmr` from the discovered live desktop instance.
    #[must_use]
    pub fn fetch_live_nmr(&mut self) -> Option<LiveNmrSnapshot> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        fetch_live_nmr(&bridge)
    }

    /// Study-level Live Bridge: lists compounds from `GET /api/study/compounds` (or `/api/study`).
    #[must_use]
    pub fn fetch_live_compounds(&mut self) -> Option<Vec<Value>> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        fetch_live_compounds(&bridge)
    }

    /// Study-level Live Bridge: switches the active compound via `POST /api/study/active-compound`.
    pub fn switch_live_compound(&mut self, compound_id: &str) -> Result<Value, AiError> {
        let bridge = resolve_live_bridge_info(&mut self.ctx).ok_or_else(|| {
            AiError::Config("no live BondSmith desktop bridge is currently connected".to_owned())
        })?;
        switch_live_compound(&bridge, compound_id)
    }

    /// Study-level Live Bridge: queries the multi-spectrum summary via `GET /api/study/spectra`
    /// (falling back to summarizing `GET /api/study` on older desktop bridge servers).
    #[must_use]
    pub fn fetch_live_spectra_summary(&mut self) -> Option<Value> {
        let bridge = resolve_live_bridge_info(&mut self.ctx)?;
        fetch_live_spectra_summary(&bridge)
    }

    /// Runs the newline-delimited JSON-RPC 2.0 loop over `reader` and `writer` until EOF,
    /// capping individual lines at [`MAX_MCP_LINE_BYTES`] (16 MiB) to prevent OOM.
    ///
    /// A scoped reader thread feeds incoming lines into a unified event channel alongside
    /// responses from the dedicated FIFO `tools/call` worker thread, while the main thread
    /// exclusively owns `writer`. This guarantees completed `tools/call` responses are flushed
    /// immediately without waiting for the next stdin line or EOF, while `ping` and
    /// `notifications/cancelled` are handled without blocking. Stdout remains 100% pure JSON-RPC.
    pub fn serve_stdio<R: BufRead + Send, W: Write>(
        &mut self,
        mut reader: R,
        mut writer: W,
    ) -> std::io::Result<()> {
        enum StdioEvent {
            Line { buf: Vec<u8>, oversized: bool },
            ReadError(std::io::Error),
            Eof,
            WorkerReply { cancel_key: String, reply: String },
        }

        let initialized = Arc::clone(&self.initialized);
        let server = Mutex::new(self);
        let cancel_tracker: Arc<Mutex<CancellationTracker>> =
            Arc::new(Mutex::new(CancellationTracker::default()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let (job_tx, job_rx) = mpsc::channel::<WorkerJob>();
        let (event_tx, event_rx) = mpsc::channel::<StdioEvent>();
        let reader_tx = event_tx.clone();
        let worker_tx = event_tx;

        let loop_res: std::io::Result<()> = std::thread::scope(|scope| {
            let worker_server = &server;
            let worker_tracker = Arc::clone(&cancel_tracker);
            let worker_in_flight = Arc::clone(&in_flight);
            scope.spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let cancel_key = request_id_key(&job.id);
                    let already_cancelled = worker_tracker
                        .lock()
                        .map(|mut t| t.take_cancelled(&cancel_key))
                        .unwrap_or(false);
                    if !already_cancelled {
                        let reply = {
                            let mut guard = worker_server
                                .lock()
                                .expect("McpServer mutex poisoned");
                            guard.dispatch_request(job.id, &job.method, &job.params)
                        };
                        let cancelled_during = worker_tracker
                            .lock()
                            .map(|mut t| t.take_cancelled(&cancel_key))
                            .unwrap_or(false);
                        if !cancelled_during {
                            let _ = worker_tx.send(StdioEvent::WorkerReply {
                                cancel_key: cancel_key.clone(),
                                reply: reply.to_string(),
                            });
                        }
                    }
                    if let Ok(mut t) = worker_tracker.lock() {
                        t.finish_in_flight(&cancel_key);
                    }
                    worker_in_flight.fetch_sub(1, Ordering::Release);
                }
            });

            scope.spawn(move || {
                loop {
                    let mut buf: Vec<u8> = Vec::new();
                    match read_bounded_line(&mut reader, &mut buf, MAX_MCP_LINE_BYTES) {
                        Ok((0, false)) => {
                            let _ = reader_tx.send(StdioEvent::Eof);
                            break;
                        }
                        Ok((_, oversized)) => {
                            if reader_tx
                                .send(StdioEvent::Line { buf, oversized })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = reader_tx.send(StdioEvent::ReadError(err));
                            break;
                        }
                    }
                }
            });

            let mut job_tx = Some(job_tx);
            let mut io_res: std::io::Result<()> = Ok(());

            while let Ok(ev) = event_rx.recv() {
                match ev {
                    StdioEvent::WorkerReply { cancel_key, reply } => {
                        let cancelled = cancel_tracker
                            .lock()
                            .map(|mut t| t.take_cancelled(&cancel_key))
                            .unwrap_or(false);
                        if !cancelled
                            && io_res.is_ok()
                            && let Err(err) = write_json_line(&mut writer, &reply)
                        {
                            io_res = Err(err);
                            job_tx.take();
                        }
                    }
                    StdioEvent::Eof => {
                        job_tx.take();
                    }
                    StdioEvent::ReadError(err) => {
                        if io_res.is_ok() {
                            io_res = Err(err);
                        }
                        job_tx.take();
                    }
                    StdioEvent::Line { buf, oversized } => {
                        if io_res.is_err() {
                            continue;
                        }
                        if oversized {
                            let err_reply = json_rpc_error(
                                Value::Null,
                                -32600,
                                format!(
                                    "Invalid Request: line exceeds maximum size of {} bytes",
                                    MAX_MCP_LINE_BYTES
                                ),
                            )
                            .to_string();
                            if let Err(err) = write_json_line(&mut writer, &err_reply) {
                                io_res = Err(err);
                                job_tx.take();
                            }
                            continue;
                        }
                        let Ok(line) = std::str::from_utf8(&buf) else {
                            let err_reply = json_rpc_error(
                                Value::Null,
                                -32700,
                                "Parse error: invalid UTF-8 in JSON-RPC line".to_owned(),
                            )
                            .to_string();
                            if let Err(err) = write_json_line(&mut writer, &err_reply) {
                                io_res = Err(err);
                                job_tx.take();
                            }
                            continue;
                        };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }

                        match parse_json_rpc_line(trimmed) {
                            ParsedLine::ImmediateError(err_val) => {
                                if let Err(err) =
                                    write_json_line(&mut writer, &err_val.to_string())
                                {
                                    io_res = Err(err);
                                    job_tx.take();
                                }
                            }
                            ParsedLine::Notification { method, params } => {
                                handle_notification(
                                    &method,
                                    &params,
                                    &initialized,
                                    &cancel_tracker,
                                );
                            }
                            ParsedLine::Request { id, method, params } => {
                                if method == "ping" {
                                    let reply = json_rpc_ok(id, json!({})).to_string();
                                    if let Err(err) = write_json_line(&mut writer, &reply) {
                                        io_res = Err(err);
                                        job_tx.take();
                                    }
                                } else if method == "tools/call"
                                    || in_flight.load(Ordering::Acquire) > 0
                                {
                                    if let Some(ref tx) = job_tx {
                                        let key = request_id_key(&id);
                                        if let Ok(mut t) = cancel_tracker.lock() {
                                            t.mark_in_flight(key);
                                        }
                                        in_flight.fetch_add(1, Ordering::AcqRel);
                                        let _ = tx.send(WorkerJob { id, method, params });
                                    }
                                } else {
                                    let reply = {
                                        let mut guard =
                                            server.lock().expect("McpServer mutex poisoned");
                                        guard.dispatch_request(id, &method, &params)
                                    };
                                    if let Err(err) =
                                        write_json_line(&mut writer, &reply.to_string())
                                    {
                                        io_res = Err(err);
                                        job_tx.take();
                                    }
                                }
                            }
                        }
                    }
                }
            }

            io_res
        });

        loop_res
    }

    /// Runs the interactive concurrent stdio loop when `W: Write + Send` (e.g. `std::io::Stdout`
    /// in `bondsmith-mcp`), allowing the worker thread to flush completed `tools/call` responses
    /// immediately even while the main thread is blocked reading the next line from `reader`.
    pub fn serve_stdio_concurrent<R: BufRead, W: Write + Send>(
        &mut self,
        mut reader: R,
        writer: W,
    ) -> std::io::Result<()> {
        let initialized = Arc::clone(&self.initialized);
        let server = Mutex::new(self);
        let writer = Mutex::new(writer);
        let cancel_tracker: Arc<Mutex<CancellationTracker>> =
            Arc::new(Mutex::new(CancellationTracker::default()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let worker_io_err: Mutex<Option<std::io::Error>> = Mutex::new(None);
        let (job_tx, job_rx) = mpsc::channel::<WorkerJob>();

        let main_res: std::io::Result<()> = std::thread::scope(|scope| {
            let worker_server = &server;
            let worker_writer = &writer;
            let worker_tracker = Arc::clone(&cancel_tracker);
            let worker_in_flight = Arc::clone(&in_flight);
            let worker_err_slot = &worker_io_err;

            scope.spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let cancel_key = request_id_key(&job.id);
                    let already_cancelled = worker_tracker
                        .lock()
                        .map(|mut t| t.take_cancelled(&cancel_key))
                        .unwrap_or(false);
                    if !already_cancelled {
                        let reply = {
                            let mut guard = worker_server
                                .lock()
                                .expect("McpServer mutex poisoned");
                            guard.dispatch_request(job.id, &job.method, &job.params)
                        };
                        let cancelled_during = worker_tracker
                            .lock()
                            .map(|mut t| t.take_cancelled(&cancel_key))
                            .unwrap_or(false);
                        if !cancelled_during {
                            let mut w = worker_writer.lock().expect("writer mutex poisoned");
                            if let Err(err) = write_json_line(&mut *w, &reply.to_string())
                                && let Ok(mut slot) = worker_err_slot.lock()
                                && slot.is_none()
                            {
                                *slot = Some(err);
                            }
                        }
                    }
                    if let Ok(mut t) = worker_tracker.lock() {
                        t.finish_in_flight(&cancel_key);
                    }
                    worker_in_flight.fetch_sub(1, Ordering::Release);
                }
            });

            let mut buf: Vec<u8> = Vec::new();
            let mut io_res: std::io::Result<()> = Ok(());
            loop {
                buf.clear();
                let (n, oversized) =
                    match read_bounded_line(&mut reader, &mut buf, MAX_MCP_LINE_BYTES) {
                        Ok(pair) => pair,
                        Err(err) => {
                            io_res = Err(err);
                            break;
                        }
                    };
                if n == 0 && !oversized {
                    break;
                }
                if oversized {
                    let err_reply = json_rpc_error(
                        Value::Null,
                        -32600,
                        format!(
                            "Invalid Request: line exceeds maximum size of {} bytes",
                            MAX_MCP_LINE_BYTES
                        ),
                    )
                    .to_string();
                    let mut w = writer.lock().expect("writer mutex poisoned");
                    if let Err(err) = write_json_line(&mut *w, &err_reply) {
                        io_res = Err(err);
                        break;
                    }
                    continue;
                }
                let Ok(line) = std::str::from_utf8(&buf) else {
                    let err_reply = json_rpc_error(
                        Value::Null,
                        -32700,
                        "Parse error: invalid UTF-8 in JSON-RPC line".to_owned(),
                    )
                    .to_string();
                    let mut w = writer.lock().expect("writer mutex poisoned");
                    if let Err(err) = write_json_line(&mut *w, &err_reply) {
                        io_res = Err(err);
                        break;
                    }
                    continue;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                match parse_json_rpc_line(trimmed) {
                    ParsedLine::ImmediateError(err_val) => {
                        let mut w = writer.lock().expect("writer mutex poisoned");
                        if let Err(err) = write_json_line(&mut *w, &err_val.to_string()) {
                            io_res = Err(err);
                            break;
                        }
                    }
                    ParsedLine::Notification { method, params } => {
                        handle_notification(&method, &params, &initialized, &cancel_tracker);
                    }
                    ParsedLine::Request { id, method, params } => {
                        if method == "ping" {
                            let reply = json_rpc_ok(id, json!({})).to_string();
                            let mut w = writer.lock().expect("writer mutex poisoned");
                            if let Err(err) = write_json_line(&mut *w, &reply) {
                                io_res = Err(err);
                                break;
                            }
                        } else if method == "tools/call" || in_flight.load(Ordering::Acquire) > 0 {
                            let key = request_id_key(&id);
                            if let Ok(mut t) = cancel_tracker.lock() {
                                t.mark_in_flight(key);
                            }
                            in_flight.fetch_add(1, Ordering::AcqRel);
                            let _ = job_tx.send(WorkerJob { id, method, params });
                        } else {
                            let reply = {
                                let mut guard =
                                    server.lock().expect("McpServer mutex poisoned");
                                guard.dispatch_request(id, &method, &params)
                            };
                            let mut w = writer.lock().expect("writer mutex poisoned");
                            if let Err(err) = write_json_line(&mut *w, &reply.to_string()) {
                                io_res = Err(err);
                                break;
                            }
                        }
                    }
                }
            }

            drop(job_tx);
            io_res
        });

        main_res?;
        if let Ok(mut slot) = worker_io_err.lock()
            && let Some(err) = slot.take()
        {
            return Err(err);
        }
        Ok(())
    }

    /// Processes a single JSON-RPC 2.0 request/notification line synchronously and returns the
    /// serialized JSON response line (or `None` for notifications).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        match parse_json_rpc_line(line) {
            ParsedLine::ImmediateError(err) => Some(err.to_string()),
            ParsedLine::Notification { method, .. } => {
                if method == "notifications/initialized" {
                    self.initialized.store(true, Ordering::Release);
                }
                None
            }
            ParsedLine::Request { id, method, params } => {
                Some(self.dispatch_request(id, &method, &params).to_string())
            }
        }
    }

    fn dispatch_request(&mut self, req_id: Value, method: &str, params: &Value) -> Value {
        match method {
            "initialize" => self.handle_initialize(req_id, params),
            "ping" => json_rpc_ok(req_id, json!({})),
            "tools/list" => self.handle_tools_list(req_id),
            "tools/call" => self.handle_tools_call(req_id, params),
            "resources/list" => self.handle_resources_list(req_id),
            "resources/read" => self.handle_resources_read(req_id, params),
            "prompts/list" => self.handle_prompts_list(req_id),
            "prompts/get" => self.handle_prompts_get(req_id, params),
            other => json_rpc_error(req_id, -32601, format!("Method not found: `{other}`")),
        }
    }

    fn handle_initialize(&mut self, id: Value, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0]);
        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            SUPPORTED_PROTOCOL_VERSIONS[0]
        };
        self.protocol_version = negotiated.to_owned();

        json_rpc_ok(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "subscribe": false, "listChanged": false },
                    "prompts": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "bondsmith-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": "BondSmith local chemistry & 1D/2D NMR MCP server (28 deterministic offline tools). Use tools for RDKit/InChI molecular properties, offline name/CAS resolution (`resolve_name_or_cas`), scientific structure validation (`validate_structure`), medicinal chemistry descriptors & ESI isotope patterns (`compute_medchem_descriptors`), reaction stoichiometry (`calculate_stoichiometry`), publication reaction schemes & chemical/LaTeX/FAIR exports (SVG/PDF/PNG/CDX/CDXML/MOL/SDF/XYZ/chemfig/TikZ/NMReData v2.0), pure-Rust Bruker 1D & Bruker/Varian/NMRPipe 2D NMR processing (`process_2d_nmr`), line-shape deconvolution (`deconvolve_nmr_region`), Fulmer (2010) trace impurity detection (`detect_nmr_impurities`), quantitative NMR purity (`compute_qnmr_purity`), offline 1H/13C NMR shift prediction (`predict_nmr_shifts`), Hungarian NMR auto-assignment (`auto_assign_nmr`), multimodal CASE regioisomer ranking (`rank_regioisomers_case`), multi-compound Supporting Information PDF/DOCX/NMReData compilation (`compile_supporting_info`), peptide/oligonucleotide/HELM biopolymer building (`build_biopolymer_helm`), local DFT-GIAO ORCA/Gaussian/xTB input deck generation (`generate_dft_giao_deck`), Boltzmann CHESHIRE DFT NMR & DP4+ diastereomer analysis (`analyze_dft_giao_nmr`), 3D conformer ring-current/Karplus forward NMR prediction (`predict_nmr_3d_forward`), exact covalent adductomics building & .mzML LC-HRMS/MS screening (`build_or_screen_adductome`), and 25-gate RDKit deterministic CASE structure verification (`verify_structure_25_gates`)."
            }),
        )
    }

    fn handle_tools_list(&self, id: Value) -> Value {
        let tools: Vec<Value> = self
            .engine
            .tool_specs()
            .into_iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                    "outputSchema": t.output_schema,
                    "annotations": t.annotations,
                })
            })
            .collect();
        json_rpc_ok(id, json!({ "tools": tools }))
    }

    fn handle_tools_call(&mut self, id: Value, params: &Value) -> Value {
        let Some(params_obj) = params.as_object() else {
            return json_rpc_error(id, -32602, "tools/call `params` must be an object".to_owned());
        };
        let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "tools/call missing `name`".to_owned());
        };
        let args = match params_obj.get("arguments") {
            None => json!({}),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                return json_rpc_error(
                    id,
                    -32602,
                    "tools/call `arguments` must be a JSON object".to_owned(),
                );
            }
        };

        let include_structured = params_obj
            .get("includeStructuredContent")
            .and_then(Value::as_bool)
            .or_else(|| {
                params_obj
                    .get("_meta")
                    .and_then(|m| m.get("includeStructuredContent"))
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false);

        match self.engine.execute(name, args, &mut self.ctx) {
            Ok(out) => {
                let mut bridge_note: Option<String> = None;
                if let Some(ref scene) = out.mutated_scene {
                    bridge_note = self.sync_scene_to_live_bridge(scene);
                }
                let mut structured = out.result;
                if let Some(note) = bridge_note
                    && let Some(obj) = structured.as_object_mut()
                {
                    obj.insert("_live_bridge".to_owned(), Value::String(note));
                }
                let text = serde_json::to_string_pretty(&structured)
                    .unwrap_or_else(|_| "{}".to_owned());
                let mut res = json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                });
                if include_structured && let Some(obj) = res.as_object_mut() {
                    obj.insert("structuredContent".to_owned(), structured);
                }
                json_rpc_ok(id, res)
            }
            Err(AiError::UnknownTool(unknown)) => {
                json_rpc_error(id, -32602, format!("Unknown tool: `{unknown}`"))
            }
            Err(AiError::InvalidArgs { message, .. })
                if message.trim_start().starts_with('{')
                    && serde_json::from_str::<Value>(&message)
                        .ok()
                        .and_then(|v| v.as_object().map(|o| o.contains_key("code")))
                        .unwrap_or(false) =>
            {
                let mut res = json!({
                    "content": [{ "type": "text", "text": message }],
                    "isError": true
                });
                if include_structured
                    && let Ok(parsed) = serde_json::from_str::<Value>(&message)
                    && let Some(obj) = res.as_object_mut()
                {
                    obj.insert("structuredContent".to_owned(), parsed);
                }
                json_rpc_ok(id, res)
            }
            Err(err) => json_rpc_ok(
                id,
                json!({
                    "content": [{ "type": "text", "text": err.to_string() }],
                    "isError": true
                }),
            ),
        }
    }

    fn refresh_live_bridge(&mut self) -> Option<LiveBridgeInfo> {
        let cfg = self.ctx.live_bridge_discovery.as_ref()?;
        let discovered = discover_live_bridge(
            cfg.url_override.as_deref(),
            cfg.token_override.as_deref(),
            cfg.discovery_file.as_deref(),
        );
        self.ctx.live_bridge = discovered.clone();
        discovered
    }

    fn sync_scene_to_live_bridge(&mut self, scene: &SceneGraph) -> Option<String> {
        // A cached bridge whose recorded desktop `pid` has exited is stale: its loopback port may
        // now belong to an unrelated process, so never send the bearer token there.
        if self
            .ctx
            .live_bridge
            .as_ref()
            .and_then(|b| b.pid)
            .is_some_and(|pid| !is_process_alive(pid))
        {
            self.ctx.live_bridge = None;
        }
        if self.ctx.live_bridge.is_none() && self.ctx.live_bridge_discovery.is_some() {
            let _ = self.refresh_live_bridge();
        }
        let bridge = self.ctx.live_bridge.clone()?;
        match self.push_scene_to_live_bridge(&bridge, scene) {
            Ok(()) => Some("pushed_to_live_window".to_owned()),
            Err(LiveBridgePushError::Retryable(first_err))
                if self.ctx.live_bridge_discovery.is_some() =>
            {
                if let Some(refreshed) = self.refresh_live_bridge() {
                    match self.push_scene_to_live_bridge(&refreshed, scene) {
                        Ok(()) => Some("pushed_to_live_window".to_owned()),
                        Err(err) => Some(format!("live_bridge_error: {err}")),
                    }
                } else {
                    Some(format!("live_bridge_error: {first_err}"))
                }
            }
            Err(err) => Some(format!("live_bridge_error: {err}")),
        }
    }

    fn handle_resources_list(&self, id: Value) -> Value {
        json_rpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "bondsmith://styles",
                        "name": "Canonical Publisher Styles",
                        "description": "All 5 canonical BondSmith journal geometry & typography styles (ACS, RSC, Wiley, Nature, Slide 16:9 HD).",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "bondsmith://solvents/fulmer",
                        "name": "Fulmer (2010) NMR Solvent Reference Table",
                        "description": "Residual 1H, 13C, and H2O chemical shifts for common deuterated NMR solvents.",
                        "mimeType": "application/json"
                    },
                    {
                        "uri": "bondsmith://active-study",
                        "name": "Active BondSmith Scene & Study Snapshot",
                        "description": "Current active SceneGraph and study summary held in the BondSmith session.",
                        "mimeType": "application/json"
                    }
                ]
            }),
        )
    }

    fn handle_resources_read(&mut self, id: Value, params: &Value) -> Value {
        let Some(uri) = params.get("uri").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "resources/read missing `uri`".to_owned());
        };
        let payload = match uri {
            "bondsmith://styles" => {
                serde_json::to_value(&self.ctx.styles).unwrap_or_else(|_| json!({}))
            }
            "bondsmith://solvents/fulmer" => fulmer_solvents_json(),
            "bondsmith://active-study" => {
                let mut live_study: Option<Value> = None;
                if let Some(bridge) = resolve_live_bridge_info(&mut self.ctx) {
                    live_study = fetch_live_study(&bridge);
                    if let Some(ref st) = live_study {
                        self.ctx.live_warnings = parse_live_study_warnings(st);
                    }
                    if let Some(sc) = fetch_live_scene(&bridge) {
                        self.ctx.live_atom_topology = Some(format_atom_topology_table(&sc));
                        self.ctx.active_scene = Some(sc);
                    }
                    if let Some(sel) = fetch_live_selection(&bridge) {
                        self.ctx.live_selection_ids = sel;
                    }
                }
                let has_live_nmr = live_study
                    .as_ref()
                    .and_then(|v| v.get("nmr_experiment"))
                    .is_some_and(|v| !v.is_null())
                    || self.ctx.live_nmr_snapshot.is_some();
                let mut active_study =
                    live_study.or_else(|| self.ctx.active_study_summary.clone());
                if self.ctx.privacy_tier.redacts_paths()
                    && let Some(ref mut study_val) = active_study
                {
                    redact_active_study_host_paths(study_val);
                }
                json!({
                    "active_study": active_study,
                    "active_scene": self.ctx.active_scene,
                    "selection_ids": self.ctx.live_selection_ids,
                    "atom_topology": self.ctx.resolved_atom_topology(),
                    "warnings": self.ctx.live_warnings,
                    "has_live_nmr": has_live_nmr,
                })
            }
            other => {
                return json_rpc_error(id, -32602, format!("Unknown resource URI: `{other}`"));
            }
        };
        let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned());
        json_rpc_ok(
            id,
            json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": text
                }]
            }),
        )
    }

    fn handle_prompts_list(&self, id: Value) -> Value {
        json_rpc_ok(
            id,
            json!({
                "prompts": [
                    {
                        "name": "draft_reaction_scheme",
                        "description": "Draft a publication-grade multi-panel reaction scheme in BondSmith using SMILES, rich-text conditions, stamps, and callout boxes.",
                        "arguments": [
                            { "name": "reaction_description", "description": "Text description or SMILES of reactants, reagents, and products", "required": true },
                            { "name": "style_id", "description": "Target journal style (acs_journal_14_4pt, rsc_journal_12_2pt, wiley_angewandte, nature_research, slide_16_9_hd)", "required": false }
                        ]
                    },
                    {
                        "name": "verify_nmr_against_structure",
                        "description": "Process a Bruker 1D NMR spectrum and run a transparent heuristic chemical-shift window consistency check against a proposed SMILES structure.",
                        "arguments": [
                            { "name": "smiles", "description": "Proposed product SMILES", "required": true },
                            { "name": "bruker_path", "description": "Path to Bruker 1D experiment folder", "required": true }
                        ]
                    },
                    {
                        "name": "write_experimental_section",
                        "description": "Generate a copy-ready Experimental Section NMR + calculated HRMS characterization paragraph in ACS, RSC, or Nature style.",
                        "arguments": [
                            { "name": "compound_name", "description": "Compound name and number", "required": true },
                            { "name": "smiles", "description": "Product SMILES", "required": true },
                            { "name": "journal", "description": "acs, rsc, or nature", "required": false }
                        ]
                    }
                ]
            }),
        )
    }

    fn handle_prompts_get(&self, id: Value, params: &Value) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "prompts/get missing `name`".to_owned());
        };
        let args = params
            .get("arguments")
            .and_then(Value::as_object);
        let arg = |k: &str, default: &str| -> String {
            args.and_then(|m| m.get(k))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default)
                .to_owned()
        };

        let (description, prompt_text) = match name {
            "draft_reaction_scheme" => {
                let rxn = arg("reaction_description", "Suzuki coupling of bromobenzene with phenylboronic acid");
                let style = arg("style_id", "acs_journal_14_4pt");
                (
                    "Build a publication-grade reaction scheme in BondSmith",
                    format!(
                        "Construct a clean publication reaction scheme in style `{style}` for: {rxn}. \
First verify every reactant and product SMILES with `analyze_molecule`, then call `build_reaction_scheme` \
with rich-text conditions above/below the arrow and clear compound labels."
                    ),
                )
            }
            "verify_nmr_against_structure" => {
                let smiles = arg("smiles", "");
                let bruker = arg("bruker_path", "");
                (
                    "Verify Bruker 1D NMR spectrum against proposed structure",
                    format!(
                        "Process the Bruker 1D NMR dataset at `{bruker}` using `process_bruker_1d_nmr`, \
then call `check_nmr_structure_consistency` against SMILES `{smiles}`. Clearly report residual solvent \
matches (Fulmer 2010), tentative shift-window findings, and emphasize that shift-window checks are \
heuristic (not DFT shift predictions)."
                    ),
                )
            }
            "write_experimental_section" => {
                let cname = arg("compound_name", "Compound 1");
                let smiles = arg("smiles", "");
                let journal = arg("journal", "acs");
                (
                    "Draft Experimental Section NMR + calculated HRMS paragraph",
                    format!(
                        "Call `analyze_molecule` and `draft_experimental_section` in `{journal}` house style \
for `{cname}` (SMILES: `{smiles}`), preserving exact CODATA/AME2020 calculated HRMS adducts to 4 decimal places."
                    ),
                )
            }
            other => {
                return json_rpc_error(id, -32602, format!("Unknown prompt: `{other}`"));
            }
        };

        json_rpc_ok(
            id,
            json!({
                "description": description,
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": prompt_text
                    }
                }]
            }),
        )
    }

    fn push_scene_to_live_bridge(
        &self,
        bridge: &LiveBridgeInfo,
        scene: &SceneGraph,
    ) -> Result<(), LiveBridgePushError> {
        let base_url = validate_loopback_bridge_url(&bridge.url)
            .map_err(|e| LiveBridgePushError::Fatal(e.to_string()))?;
        let url = format!("{}/api/scene", base_url.as_str().trim_end_matches('/'));
        let mut req = self.http.post(&url).json(&json!({ "scene": scene }));
        if !bridge.token.is_empty() {
            req = req
                .header("X-BondSmith-Token", bridge.token.expose())
                .bearer_auth(bridge.token.expose());
        }
        let resp = req
            .send()
            .map_err(|e| LiveBridgePushError::Retryable(e.without_url().to_string()))?;
        if resp.status().as_u16() == 401 {
            return Err(LiveBridgePushError::Retryable(format!(
                "HTTP {}",
                resp.status()
            )));
        }
        if !resp.status().is_success() {
            return Err(LiveBridgePushError::Fatal(format!(
                "HTTP {}",
                resp.status()
            )));
        }
        Ok(())
    }
}

enum LiveBridgePushError {
    Retryable(String),
    Fatal(String),
}

impl std::fmt::Display for LiveBridgePushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(s) | Self::Fatal(s) => f.write_str(s),
        }
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<(usize, bool)> {
    let mut limited = reader.by_ref().take((max_bytes as u64).saturating_add(1));
    let n = limited.read_until(b'\n', buf)?;
    if n > max_bytes {
        // Drain the remainder of this oversized line until '\n' or EOF without allocating.
        if buf.last() != Some(&b'\n') {
            loop {
                let avail = reader.fill_buf()?;
                if avail.is_empty() {
                    break;
                }
                if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                    reader.consume(pos + 1);
                    break;
                }
                let len = avail.len();
                reader.consume(len);
            }
        }
        buf.clear();
        return Ok((0, true));
    }
    Ok((n, false))
}

struct WorkerJob {
    id: Value,
    method: String,
    params: Value,
}

enum ParsedLine {
    ImmediateError(Value),
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

fn parse_json_rpc_line(line: &str) -> ParsedLine {
    let req: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(err) => {
            return ParsedLine::ImmediateError(json_rpc_error(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            ));
        }
    };

    let Some(obj) = req.as_object() else {
        return ParsedLine::ImmediateError(json_rpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON-RPC 2.0 object".to_owned(),
        ));
    };

    // Validate `id` when present: MCP RequestId must be a non-null string or number.
    let id = match obj.get("id") {
        None => None,
        Some(v) if v.is_string() || v.is_number() => Some(v.clone()),
        Some(_) => {
            return ParsedLine::ImmediateError(json_rpc_error(
                Value::Null,
                -32600,
                "Invalid Request: `id` must be a non-null string or number".to_owned(),
            ));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return ParsedLine::ImmediateError(json_rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: `jsonrpc` must be \"2.0\"".to_owned(),
        ));
    }

    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    else {
        return ParsedLine::ImmediateError(json_rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: missing or non-string `method`".to_owned(),
        ));
    };

    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    match id {
        None => ParsedLine::Notification {
            method: method.to_owned(),
            params,
        },
        Some(req_id) => ParsedLine::Request {
            id: req_id,
            method: method.to_owned(),
            params,
        },
    }
}

fn request_id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| id.to_string())
}

fn handle_notification(
    method: &str,
    params: &Value,
    initialized: &Arc<AtomicBool>,
    cancel_tracker: &Arc<Mutex<CancellationTracker>>,
) {
    match method {
        "notifications/initialized" => {
            initialized.store(true, Ordering::Release);
        }
        "notifications/cancelled" => {
            if let Some(req_id) = params
                .get("requestId")
                .filter(|v| v.is_string() || v.is_number())
                && let Ok(mut tracker) = cancel_tracker.lock()
            {
                tracker.record_cancel(request_id_key(req_id));
            }
        }
        _ => {}
    }
}

fn write_json_line<W: Write>(writer: &mut W, line: &str) -> std::io::Result<()> {
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ExportFormat, ExportedFigure, FigureExporter};
    use chem_model::{AtomId, JournalStyle, SceneAtom};
    use std::io::BufReader;
    use std::net::{Shutdown, TcpListener, TcpStream};

    #[test]
    fn bh5_p0_2_cancellation_tracker_bounds_size_length_and_ignores_non_inflight() {
        let mut tracker = CancellationTracker::default();

        // 1. Non-in-flight IDs must be ignored so floods cannot grow memory.
        for i in 0..5_000 {
            assert!(!tracker.record_cancel(format!("\"ghost_{i}\"")));
        }
        assert_eq!(tracker.cancelled_len(), 0);

        // 2. Oversized IDs (> MAX_CANCELLED_ID_BYTES) must be ignored.
        let huge = format!("\"{}\"", "x".repeat(MAX_CANCELLED_ID_BYTES + 32));
        tracker.mark_in_flight(huge.clone());
        assert!(!tracker.record_cancel(huge));
        assert_eq!(tracker.cancelled_len(), 0);

        // 3. In-flight cancellations are capped at MAX_CANCELLED_IDS with FIFO eviction.
        for i in 0..(MAX_CANCELLED_IDS + 25) {
            let key = format!("\"req_{i}\"");
            tracker.mark_in_flight(key.clone());
            assert!(tracker.record_cancel(key));
        }
        assert_eq!(tracker.cancelled_len(), MAX_CANCELLED_IDS);
        assert!(
            !tracker.take_cancelled("\"req_0\""),
            "oldest entry must be FIFO-evicted once cap is exceeded"
        );
        let newest = format!("\"req_{}\"", MAX_CANCELLED_IDS + 24);
        assert!(
            tracker.take_cancelled(&newest),
            "newest in-flight cancellation must be retained"
        );
        tracker.finish_in_flight(&newest);
    }

    #[test]
    fn bh5_p1_4_serve_stdio_flushes_tools_call_reply_without_waiting_for_next_line_or_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let reader = BufReader::new(stream.try_clone().expect("clone"));
            let writer = stream;
            let mut server = McpServer::new(ToolContext::new());
            server.serve_stdio(reader, writer).expect("serve_stdio");
        });

        let mut client_write = TcpStream::connect(addr).expect("connect");
        let client_read_stream = client_write.try_clone().expect("clone client");
        client_read_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client_read = BufReader::new(client_read_stream);

        // Send a single tools/call and intentionally keep the write half OPEN (no 2nd line, no EOF).
        writeln!(
            client_write,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 77,
                "method": "tools/call",
                "params": { "name": "lookup_reagent", "arguments": { "query": "HATU" } }
            })
        )
        .unwrap();
        client_write.flush().unwrap();

        let mut reply_line = String::new();
        let n = client_read
            .read_line(&mut reply_line)
            .expect("serve_stdio must flush tools/call response immediately without deadlock");
        assert!(n > 0);
        let reply: Value = serde_json::from_str(reply_line.trim()).expect("valid JSON-RPC");
        assert_eq!(reply["id"], 77);
        assert!(reply.get("result").is_some(), "expected result: {reply}");

        let _ = client_write.shutdown(Shutdown::Write);
        server_thread.join().expect("server exits cleanly on EOF");
    }

    #[test]
    fn bh5_p2_4_notifications_initialized_sets_flag_while_worker_holds_server_lock() {
        struct BlockingExporter {
            started: Mutex<Option<mpsc::Sender<()>>>,
            release: Mutex<mpsc::Receiver<()>>,
        }

        impl FigureExporter for BlockingExporter {
            fn export(
                &self,
                _scene: &SceneGraph,
                _style: &JournalStyle,
                format: ExportFormat,
            ) -> Result<ExportedFigure, AiError> {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self
                    .release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                Ok(ExportedFigure {
                    format,
                    bytes: b"<svg/>".to_vec(),
                    width_pt: 10.0,
                    height_pt: 10.0,
                })
            }
        }

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let exporter = Arc::new(BlockingExporter {
            started: Mutex::new(Some(started_tx)),
            release: Mutex::new(release_rx),
        });
        let mut g = SceneGraph::new("acs_journal_14_4pt");
        g.atoms.push(SceneAtom::new(AtomId(1), "C", 0.0, 0.0));
        let ctx = ToolContext::new().with_scene(g).with_exporter(exporter);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();

        let server_thread = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let reader = BufReader::new(stream.try_clone().expect("clone"));
            let writer = stream;
            let mut server = McpServer::new(ctx);
            server.serve_stdio(reader, writer).expect("serve_stdio");
            server.is_initialized()
        });

        let mut client_write = TcpStream::connect(addr).expect("connect");
        let client_read_stream = client_write.try_clone().expect("clone client");
        client_read_stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client_read = BufReader::new(client_read_stream);

        // Start slow tools/call so the worker holds `server.lock()`.
        writeln!(
            client_write,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "export_publication_figure", "arguments": { "format": "svg" } }
            })
        )
        .unwrap();
        client_write.flush().unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("worker must hold server lock");

        // Send notifications/initialized WHILE worker holds server lock, then barrier ping.
        writeln!(
            client_write,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} })
        )
        .unwrap();
        writeln!(
            client_write,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" })
        )
        .unwrap();
        client_write.flush().unwrap();

        let mut ping_line = String::new();
        client_read.read_line(&mut ping_line).expect("read ping");
        assert_eq!(serde_json::from_str::<Value>(ping_line.trim()).unwrap()["id"], 2);

        let _ = release_tx.send(());
        let _ = client_write.shutdown(Shutdown::Write);

        let was_initialized = server_thread.join().expect("server thread join");
        assert!(
            was_initialized,
            "notifications/initialized must never be dropped when worker holds server mutex"
        );
    }
}
