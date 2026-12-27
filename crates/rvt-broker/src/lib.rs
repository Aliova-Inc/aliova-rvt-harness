pub mod compiler;
pub mod config;
pub mod locks;
pub mod pipe;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use compiler::CompileServerClient;
use config::BrokerConfig;
use locks::LockManager;
use pipe::{create_secure_pipe_server, send_host_request};
use rand::RngCore;
use rvt_cfb::{central_identity_from_info, inspect_rvt_file, normalize_file_path};
use rvt_ledger::{LedgerStore, NewLedgerEntry};
use rvt_protocol::{
    BrokerCommand, BrokerRequest, BrokerResponse, CallerContext, CentralIdentity, ChangeCounts,
    CompileRequest, DialogObservation, DocRef, DocumentSummary, ErrorCode, HostCommand,
    HostRequest, InstanceMetrics, InstanceRef, InstanceState, InstanceSummary, LeaseMode,
    LeaseSummary, MachineSnapshot, PillPosition, PressureLevel, RvtError, StatusPayload,
    SyncIncluded, TransactionChange,
};
use rvt_win32::{
    click_dialog_button, current_desktop_name, discover_revit_installs, enumerate_revit_dialogs,
    is_process_alive, resolve_unc_path, sample_machine, sample_process_metrics,
    terminate_process_force, OverlayAction, OverlayHandle, OverlaySnapshot,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

#[derive(Debug, Clone)]
struct TrackedInstance {
    summary: InstanceSummary,
    token: String,
    revit_dir: Option<String>,
    target_tfm: String,
    exec_slot: Arc<AsyncMutex<()>>,
    pending_runs_by_doc: HashMap<String, Vec<String>>,
    pending_human_by_doc: HashMap<String, u32>,
    last_used: DateTime<Utc>,
}

pub struct Broker {
    pub config: BrokerConfig,
    pub ledger: Arc<LedgerStore>,
    pub locks: Arc<LockManager>,
    compiler: Option<Arc<CompileServerClient>>,
    instances: Mutex<HashMap<u32, TrackedInstance>>,
    session_assemblies: Mutex<HashMap<String, Vec<String>>>,
    last_machine: Mutex<MachineSnapshot>,
    last_dialogs: Mutex<Vec<DialogObservation>>,
    pill_position: Mutex<PillPosition>,
    overlay_preview_until: Mutex<Option<DateTime<Utc>>>,
    overlay: Mutex<Option<OverlayHandle>>,
    started_at: DateTime<Utc>,
    shutdown_notify: Arc<Notify>,
}

impl Broker {
    pub fn new(config: BrokerConfig) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&config.rvt_home)?;
        let ledger = Arc::new(LedgerStore::open(config.ledger_db_path())?);
        let locks = Arc::new(LockManager::new(ledger.clone()));
        let compiler = config
            .rvtc_path
            .clone()
            .map(|p| Arc::new(CompileServerClient::new(p)));
        let machine = sample_machine(&config.memory_thresholds).unwrap_or_else(|_| MachineSnapshot {
            pressure: PressureLevel::Green,
            memory_load_pct: 0,
            total_ram_gb: 0.0,
            avail_gb: 0.0,
            commit_used_gb: 0.0,
            commit_limit_gb: 0.0,
            commit_load_pct: 0,
            temp_disk_free_gb: 0.0,
            warnings: Vec::new(),
            sampled_at: Utc::now(),
        });

        let initial_pill = config.pill_position;
        Ok(Arc::new(Self {
            config,
            ledger,
            locks,
            compiler,
            instances: Mutex::new(HashMap::new()),
            session_assemblies: Mutex::new(HashMap::new()),
            last_machine: Mutex::new(machine),
            last_dialogs: Mutex::new(Vec::new()),
            pill_position: Mutex::new(initial_pill),
            overlay_preview_until: Mutex::new(None),
            overlay: Mutex::new(None),
            started_at: Utc::now(),
            shutdown_notify: Arc::new(Notify::new()),
        }))
    }

    pub fn shutdown_handle(&self) -> Arc<Notify> {
        self.shutdown_notify.clone()
    }

    pub async fn run_server(self: Arc<Self>) -> Result<()> {
        let pipe_name = self.config.broker_pipe.clone();
        let mut server = create_secure_pipe_server(&pipe_name, true)?;

        let monitor_handle = if self.config.enable_background_monitors {
            let b = self.clone();
            Some(tokio::spawn(async move {
                b.background_monitor_loop().await;
            }))
        } else {
            None
        };

        if self.config.enable_background_monitors && self.config.enable_overlay {
            let rt_handle = tokio::runtime::Handle::current();
            let b_cb = self.clone();
            let initial_snap = self.build_overlay_snapshot();
            let handle = OverlayHandle::start(initial_snap, move |action| {
                let b = b_cb.clone();
                match action {
                    OverlayAction::SetPosition(pos) => {
                        *b.pill_position.lock().unwrap() = pos;
                        let _ = config::save_pill_position(&b.config.rvt_home, pos);
                        b.sync_overlay();
                    }
                    OverlayAction::StopManagedInstances => {
                        rt_handle.spawn(async move {
                            let pids: Vec<u32> = b
                                .instances
                                .lock()
                                .unwrap()
                                .values()
                                .filter(|i| i.summary.managed && i.summary.state != InstanceState::Exited)
                                .map(|i| i.summary.pid)
                                .collect();
                            for pid in pids {
                                let _ = b.stop_managed_instance(pid, false).await;
                            }
                            b.sync_overlay();
                        });
                    }
                }
            });
            *self.overlay.lock().unwrap() = Some(handle);
        }

        let shutdown = self.shutdown_notify.clone();
        loop {
            tokio::select! {
                _ = shutdown.notified() => {
                    break;
                }
                res = server.connect() => {
                    res?;
                    let connected = server;
                    server = create_secure_pipe_server(&pipe_name, false)?;
                    let broker = self.clone();
                    tokio::spawn(async move {
                        let _ = broker.handle_pipe_connection(connected).await;
                    });
                }
            }
        }

        if let Some(ov) = self.overlay.lock().unwrap().take() {
            ov.shutdown();
        }
        if let Some(h) = monitor_handle {
            h.abort();
        }
        if let Some(ref c) = self.compiler {
            c.shutdown().await;
        }
        Ok(())
    }

    async fn handle_pipe_connection(
        self: Arc<Self>,
        pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    ) -> Result<()> {
        let (read_half, mut write_half) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        while reader.read_line(&mut line).await? > 0 {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let resp = match serde_json::from_str::<BrokerRequest>(trimmed) {
                    Ok(req) => self.handle_request(req).await,
                    Err(e) => self.error_response(RvtError::new(
                        ErrorCode::InvalidRequest,
                        format!("Invalid broker request JSON: {e}"),
                    )),
                };
                let mut out = serde_json::to_string(&resp)?;
                out.push('\n');
                write_half.write_all(out.as_bytes()).await?;
                write_half.flush().await?;
            }
            line.clear();
        }
        Ok(())
    }

    async fn background_monitor_loop(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;
            self.run_monitor_tick().await;
        }
    }

    pub async fn run_monitor_tick(&self) {
        let machine = match sample_machine(&self.config.memory_thresholds) {
            Ok(m) => {
                *self.last_machine.lock().unwrap() = m.clone();
                m
            }
            Err(_) => self.machine_snapshot(),
        };

        let dead_sessions = self.locks.reap_dead_and_expired(is_process_alive);
        for sid in dead_sessions {
            self.notify_instances_session_ended(&sid).await;
            self.session_assemblies.lock().unwrap().remove(&sid);
        }

        let mut dialogs = enumerate_revit_dialogs();
        let managed_pids: Vec<u32> = self
            .instances
            .lock()
            .unwrap()
            .values()
            .filter(|i| i.summary.managed)
            .map(|i| i.summary.pid)
            .collect();

        for d in &mut dialogs {
            let is_managed = managed_pids.contains(&d.pid);
            for rule in &self.config.dialog_rules {
                if rule.managed_only && !is_managed {
                    continue;
                }
                if d.title
                    .to_ascii_lowercase()
                    .contains(&rule.title_contains.to_ascii_lowercase())
                {
                    d.matched_rule = Some(rule.name.clone());
                    if (rule.action == "click" || rule.action == "deny_addin") && is_managed {
                        if let Some(ref btn) = rule.button_text {
                            if click_dialog_button(d.hwnd, btn) {
                                d.action_taken = Some(format!("clicked:{btn}"));
                            }
                        }
                    } else {
                        d.action_taken = Some("reported".to_string());
                    }
                    break;
                }
            }
        }
        *self.last_dialogs.lock().unwrap() = dialogs.clone();

        let now = Utc::now();
        let mut to_close_lru: Vec<u32> = Vec::new();
        let mut crashed_managed: Vec<u32> = Vec::new();
        {
            let mut map = self.instances.lock().unwrap();
            for inst in map.values_mut() {
                if !is_process_alive(inst.summary.pid) {
                    inst.summary.state = InstanceState::Exited;
                    self.locks.release_central_claims_for_pid(inst.summary.pid);
                    continue;
                }

                if let Ok(mut m) = sample_process_metrics(inst.summary.pid) {
                    m.leaked_bytes = inst.summary.metrics.leaked_bytes;
                    m.pinned_runs = inst.summary.metrics.pinned_runs;
                    inst.summary.metrics = m;
                }

                let dlg = dialogs.iter().find(|d| d.pid == inst.summary.pid && d.action_taken.as_deref() != Some("clicked:Do Not Load"));
                if let Some(d) = dlg {
                    inst.summary.blocking_dialog = Some(d.title.clone());
                    if inst.summary.state != InstanceState::Exited {
                        inst.summary.state = InstanceState::Blocked;
                    }
                }

                if inst.summary.managed {
                    if let Some(ref b) = inst.summary.blocking_dialog {
                        let low = b.to_ascii_lowercase();
                        if low.contains("fatal_error") || low.contains("fatal error") || low.contains("cannot continue") {
                            crashed_managed.push(inst.summary.pid);
                        }
                    }
                }

                let stale_secs = (now - inst.summary.last_heartbeat).num_seconds().max(0) as u64;
                if stale_secs > self.config.unresponsive_timeout_secs
                    && inst.summary.state != InstanceState::Launching
                    && inst.summary.state != InstanceState::Exited
                {
                    inst.summary.state = InstanceState::Unresponsive;
                }

                if inst.summary.managed {
                    let age_secs = (now - inst.summary.started_at).num_seconds().max(0) as u64;
                    if inst.summary.metrics.private_bytes >= self.config.instance_memory_ceiling_bytes
                        || inst.summary.metrics.leaked_bytes >= self.config.instance_leak_budget_bytes
                        || age_secs >= self.config.max_instance_age_secs
                    {
                        inst.summary.recycle_pending = true;
                    }
                }
            }

            if machine.pressure >= PressureLevel::Red {
                let mut idle_managed: Vec<(u32, DateTime<Utc>)> = map
                    .values()
                    .filter(|i| {
                        i.summary.managed
                            && matches!(i.summary.state, InstanceState::Ready | InstanceState::Idle)
                            && i.summary.documents.iter().all(|d| !d.is_modified)
                    })
                    .map(|i| (i.summary.pid, i.last_used))
                    .collect();
                idle_managed.sort_by_key(|(_, lu)| *lu);
                if let Some((pid, _)) = idle_managed.first() {
                    to_close_lru.push(*pid);
                }
            }
        }

        for pid in crashed_managed {
            let _ = self.stop_managed_instance(pid, true).await;
        }
        for pid in to_close_lru {
            let _ = self.stop_managed_instance(pid, false).await;
        }
        self.sync_overlay();
    }

    pub fn machine_snapshot(&self) -> MachineSnapshot {
        self.last_machine.lock().unwrap().clone()
    }

    pub async fn handle_request(&self, req: BrokerRequest) -> BrokerResponse {
        if let Some(ref sid) = req.caller.session_id {
            self.locks.touch_session(sid);
        }

        match req.command {
            BrokerCommand::Ping => self.ok_json(serde_json::json!({
                "pong": true,
                "broker_pid": std::process::id(),
                "started_at": self.started_at
            })),

            BrokerCommand::Shutdown => {
                self.shutdown_notify.notify_waiters();
                self.ok_json(serde_json::json!({"shutting_down": true}))
            }

            BrokerCommand::Status => {
                let payload = StatusPayload {
                    broker_pid: std::process::id(),
                    broker_desktop: Some(current_desktop_name()),
                    started_at: self.started_at,
                    instances: self
                        .instances
                        .lock()
                        .unwrap()
                        .values()
                        .map(|i| i.summary.clone())
                        .collect(),
                    sessions: self.locks.list_sessions(),
                    leases: self.locks.list_leases(),
                    central_claims: self.locks.list_central_claims(),
                    dialogs: self.last_dialogs.lock().unwrap().clone(),
                };
                self.ok_json(serde_json::to_value(payload).unwrap_or_default())
            }

            BrokerCommand::SessionStart { name, ttl_secs } => {
                let sess = self.locks.start_session(
                    name,
                    req.caller.agent_label.clone(),
                    req.caller.parent_pid,
                    req.caller.process_chain.clone(),
                    ttl_secs,
                );
                self.ok_json(serde_json::to_value(sess).unwrap_or_default())
            }

            BrokerCommand::SessionEnd { session_id } => {
                self.notify_instances_session_ended(&session_id).await;
                self.session_assemblies.lock().unwrap().remove(&session_id);
                match self.locks.end_session(&session_id) {
                    Some(ended) => self.ok_json(serde_json::to_value(ended).unwrap_or_default()),
                    None => self.error_response(RvtError::new(
                        ErrorCode::SessionNotFound,
                        format!("Session '{session_id}' not found."),
                    )),
                }
            }

            BrokerCommand::SessionList => {
                self.ok_json(serde_json::to_value(self.locks.list_sessions()).unwrap_or_default())
            }

            BrokerCommand::InstanceList => {
                let list: Vec<InstanceSummary> = self
                    .instances
                    .lock()
                    .unwrap()
                    .values()
                    .map(|i| i.summary.clone())
                    .collect();
                self.ok_json(serde_json::to_value(list).unwrap_or_default())
            }

            BrokerCommand::InstanceLaunch {
                year,
                hidden,
                language,
                force,
                wait_ready_secs,
            } => {
                self.handle_instance_launch(year, hidden, language, force, wait_ready_secs)
                    .await
            }

            BrokerCommand::InstanceRecycle { target } => {
                let Some(pid) = self.resolve_instance_pid(&target) else {
                    return self.error_response(RvtError::new(
                        ErrorCode::InstanceNotFound,
                        format!("Instance '{target}' not found (pass PID, instance_id, or @year)."),
                    ));
                };
                self.handle_instance_recycle(pid).await
            }

            BrokerCommand::InstanceStop { target, force } => {
                let Some(pid) = self.resolve_instance_pid(&target) else {
                    return self.error_response(RvtError::new(
                        ErrorCode::InstanceNotFound,
                        format!("Instance '{target}' not found (pass PID, instance_id, or @year)."),
                    ));
                };
                match self.stop_managed_instance(pid, force).await {
                    Ok(v) => self.ok_json(v),
                    Err(e) => self.error_response(e),
                }
            }

            BrokerCommand::HostRegister {
                instance_id,
                pid,
                year,
                build,
                managed,
                pipe_name,
                token,
                documents,
            } => {
                self.handle_host_register(
                    instance_id,
                    pid,
                    year,
                    build,
                    managed,
                    pipe_name,
                    token,
                    documents,
                )
            }

            BrokerCommand::HostHeartbeat {
                pid,
                token,
                state,
                blocking_dialog,
                documents,
                leaked_bytes,
                pinned_runs,
            } => self.handle_host_heartbeat(
                pid,
                token,
                state,
                blocking_dialog,
                documents,
                leaked_bytes,
                pinned_runs,
            ),

            BrokerCommand::HostCheckCentralOpen {
                pid,
                token,
                central,
                is_detached,
            } => self.handle_host_check_central_open(pid, token, central, is_detached),

            BrokerCommand::HostReportExternalTx {
                pid,
                token,
                doc_id,
                doc_path,
                central_identity,
                actor_kind,
                windows_user,
                transactions,
                doc_version_after,
            } => self.handle_host_report_external_tx(
                pid,
                token,
                doc_id,
                doc_path,
                central_identity,
                actor_kind,
                windows_user,
                transactions,
                doc_version_after,
            ),

            BrokerCommand::Open {
                model_path,
                ui,
                detach,
                readonly,
                allow_upgrade,
                year,
                wait_secs,
            } => {
                self.handle_open(
                    &req.caller,
                    model_path,
                    ui,
                    detach,
                    readonly,
                    allow_upgrade,
                    year,
                    wait_secs,
                )
                .await
            }

            BrokerCommand::Run {
                doc,
                source,
                snippet_mode,
                title,
                args,
                timeout_secs,
                dry_run,
                read_only,
                no_tx_group,
                wait_secs,
            } => {
                self.handle_run(
                    &req.caller,
                    doc,
                    source,
                    snippet_mode,
                    title,
                    args,
                    timeout_secs,
                    dry_run,
                    read_only,
                    no_tx_group,
                    wait_secs,
                )
                .await
            }

            BrokerCommand::Query {
                doc,
                category,
                params,
                limit,
                wait_secs,
            } => {
                self.handle_query(&req.caller, doc, category, params, limit, wait_secs)
                    .await
            }

            BrokerCommand::Screenshot {
                doc,
                view,
                out_path,
                width,
                isolate_ids,
                section_box,
                wait_secs,
            } => {
                self.handle_screenshot(
                    &req.caller,
                    doc,
                    view,
                    out_path,
                    width,
                    isolate_ids,
                    section_box,
                    wait_secs,
                )
                .await
            }

            BrokerCommand::Overlay {
                position,
                preview_secs,
            } => self.handle_overlay(position, preview_secs),

            BrokerCommand::Save {
                doc,
                preview_view,
                wait_secs,
            } => {
                self.handle_save(&req.caller, doc, preview_view, wait_secs)
                    .await
            }

            BrokerCommand::Sync {
                doc,
                comment,
                compact,
                wait_secs,
            } => {
                self.handle_sync(&req.caller, doc, comment, compact, wait_secs)
                    .await
            }

            BrokerCommand::Close {
                doc,
                save,
                wait_secs,
            } => self.handle_close(&req.caller, doc, save, wait_secs).await,

            BrokerCommand::LeaseAcquire {
                doc,
                mode,
                wait_secs,
                ttl_secs,
            } => {
                let machine = self.machine_snapshot();
                if mode != LeaseMode::Read && machine.pressure == PressureLevel::Critical {
                    let mut err = RvtError::new(
                        ErrorCode::MemoryRefused,
                        "Machine memory is Critical; new write leases are refused.",
                    );
                    err.retry_after_secs = Some(15);
                    return self.error_response(err);
                }
                let sid = req
                    .caller
                    .session_id
                    .clone()
                    .unwrap_or_else(|| format!("ephemeral_{}", req.caller.caller_pid));
                let pid = self.find_doc_instance(&doc).map(|(p, _)| p);
                match self
                    .locks
                    .acquire_lease(
                        &doc,
                        pid,
                        &sid,
                        &req.caller.agent_label,
                        mode,
                        true,
                        ttl_secs,
                        wait_secs,
                    )
                    .await
                {
                    Ok((lease, _, waited_ms)) => {
                        let mut resp =
                            self.ok_json(serde_json::to_value(&lease).unwrap_or_default());
                        resp.lease = Some(LeaseSummary {
                            id: lease.lease_id,
                            mode: lease.mode,
                            waited_ms,
                            held_ms: 0,
                        });
                        resp
                    }
                    Err(e) => self.error_response(e),
                }
            }

            BrokerCommand::LeaseRenew { lease_id, ttl_secs } => {
                match self.locks.renew_lease(&lease_id, ttl_secs) {
                    Some(l) => self.ok_json(serde_json::to_value(l).unwrap_or_default()),
                    None => self.error_response(RvtError::new(
                        ErrorCode::InvalidRequest,
                        format!("Lease '{lease_id}' not found or already released."),
                    )),
                }
            }

            BrokerCommand::LeaseRelease { lease_id } => {
                let released = self.locks.release_lease(&lease_id);
                self.ok_json(serde_json::json!({ "lease_id": lease_id, "released": released }))
            }

            BrokerCommand::LeaseList => {
                self.ok_json(serde_json::to_value(self.locks.list_leases()).unwrap_or_default())
            }

            BrokerCommand::Blame { element_ref, doc } => {
                match self.ledger.blame(&element_ref, doc.as_deref()) {
                    Ok(rows) => self.ok_json(serde_json::to_value(rows).unwrap_or_default()),
                    Err(e) => self.error_response(RvtError::new(
                        ErrorCode::InternalError,
                        e.to_string(),
                    )),
                }
            }

            BrokerCommand::Log {
                doc,
                agent,
                since,
                limit,
                verbose,
            } => {
                let res = if verbose {
                    self.ledger
                        .log(doc.as_deref(), agent.as_deref(), since, limit)
                        .map(|rows| serde_json::to_value(rows).unwrap_or_default())
                } else {
                    self.ledger
                        .log_compact(doc.as_deref(), agent.as_deref(), since, limit)
                        .map(|rows| serde_json::to_value(rows).unwrap_or_default())
                };
                match res {
                    Ok(v) => self.ok_json(v),
                    Err(e) => self.error_response(RvtError::new(
                        ErrorCode::InternalError,
                        e.to_string(),
                    )),
                }
            }

            BrokerCommand::Show { run_id } => match self.ledger.show(&run_id) {
                Ok(Some(rec)) => self.ok_json(serde_json::to_value(rec).unwrap_or_default()),
                Ok(None) => self.error_response(RvtError::new(
                    ErrorCode::InvalidRequest,
                    format!("Run '{run_id}' not found in ledger."),
                )),
                Err(e) => self.error_response(RvtError::new(ErrorCode::InternalError, e.to_string())),
            },

            BrokerCommand::Diff { run_id } => match self.ledger.diff(&run_id) {
                Ok(Some(rec)) => self.ok_json(serde_json::to_value(rec).unwrap_or_default()),
                Ok(None) => self.error_response(RvtError::new(
                    ErrorCode::InvalidRequest,
                    format!("Run '{run_id}' not found in ledger."),
                )),
                Err(e) => self.error_response(RvtError::new(ErrorCode::InternalError, e.to_string())),
            },

            BrokerCommand::LedgerVerify => match self.ledger.verify_chain() {
                Ok(rep) => self.ok_json(serde_json::to_value(rep).unwrap_or_default()),
                Err(e) => self.error_response(RvtError::new(ErrorCode::InternalError, e.to_string())),
            },

            BrokerCommand::LedgerExport => match self.ledger.export_jsonl() {
                Ok(jsonl) => self.ok_json(serde_json::json!({ "jsonl": jsonl })),
                Err(e) => self.error_response(RvtError::new(ErrorCode::InternalError, e.to_string())),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_host_register(
        &self,
        instance_id: String,
        pid: u32,
        year: u16,
        build: Option<String>,
        managed: bool,
        pipe_name: String,
        token: String,
        documents: Vec<DocumentSummary>,
    ) -> BrokerResponse {
        let now = Utc::now();
        let installs = discover_revit_installs(self.config.addins_root_override.as_deref());
        let matched = installs.iter().find(|i| i.year == year);
        let revit_dir = matched.map(|i| i.install_dir.clone());
        let target_tfm = matched
            .map(|i| i.target_tfm.clone())
            .unwrap_or_else(|| rvt_protocol::default_tfm_for_year(year).to_string());

        let state = if documents.is_empty() {
            InstanceState::Ready
        } else {
            InstanceState::Idle
        };

        for d in &documents {
            if !d.is_detached {
                if let Some(ref cid) = d.central_identity {
                    let resolved_cid = resolve_central_identity(cid);
                    let _ = self
                        .locks
                        .claim_central(&resolved_cid, pid, year, None, d.id.clone());
                }
            }
        }

        let summary = InstanceSummary {
            instance_id: instance_id.clone(),
            pid,
            year,
            experimental: rvt_protocol::is_experimental_year(year),
            build,
            managed,
            state,
            pipe_name,
            started_at: now,
            last_heartbeat: now,
            current_run_id: None,
            current_holder: None,
            current_task: None,
            blocking_dialog: None,
            recycle_pending: false,
            documents,
            metrics: InstanceMetrics::default(),
        };

        let mut map = self.instances.lock().unwrap();
        let exec_slot = map
            .get(&pid)
            .map(|existing| existing.exec_slot.clone())
            .unwrap_or_else(|| Arc::new(AsyncMutex::new(())));

        map.insert(
            pid,
            TrackedInstance {
                summary: summary.clone(),
                token,
                revit_dir,
                target_tfm,
                exec_slot,
                pending_runs_by_doc: HashMap::new(),
                pending_human_by_doc: HashMap::new(),
                last_used: now,
            },
        );

        self.ok_json(serde_json::to_value(summary).unwrap_or_default())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_host_heartbeat(
        &self,
        pid: u32,
        token: String,
        state: InstanceState,
        blocking_dialog: Option<String>,
        documents: Vec<DocumentSummary>,
        leaked_bytes: u64,
        pinned_runs: u32,
    ) -> BrokerResponse {
        let mut map = self.instances.lock().unwrap();
        let Some(inst) = map.get_mut(&pid) else {
            return self.error_response(RvtError::new(
                ErrorCode::InstanceNotFound,
                format!("Instance PID {pid} not registered."),
            ));
        };
        if inst.token != token {
            return self.error_response(RvtError::new(
                ErrorCode::InvalidRequest,
                "Invalid host token.",
            ));
        }
        inst.summary.last_heartbeat = Utc::now();
        if inst.summary.state != InstanceState::Quarantined {
            inst.summary.state = state;
        }
        inst.summary.blocking_dialog = blocking_dialog;
        inst.summary.documents = documents;
        inst.summary.metrics.leaked_bytes = leaked_bytes;
        inst.summary.metrics.pinned_runs = pinned_runs;
        self.ok_json(serde_json::json!({"ok": true}))
    }

    fn handle_host_check_central_open(
        &self,
        pid: u32,
        token: String,
        central: CentralIdentity,
        is_detached: bool,
    ) -> BrokerResponse {
        if is_detached {
            return self.ok_json(serde_json::json!({"allowed": true}));
        }
        {
            let map = self.instances.lock().unwrap();
            if let Some(inst) = map.get(&pid) {
                if inst.token != token {
                    return self.error_response(RvtError::new(
                        ErrorCode::InvalidRequest,
                        "Invalid host token.",
                    ));
                }
            }
        }
        let resolved = match central {
            CentralIdentity::File { ref unc_path } => {
                if Path::new(unc_path).exists() {
                    if let Ok(info) = inspect_rvt_file(unc_path) {
                        central_identity_from_info(&info, resolve_unc_path)
                            .unwrap_or_else(|| resolve_central_identity(&central))
                    } else {
                        resolve_central_identity(&central)
                    }
                } else {
                    resolve_central_identity(&central)
                }
            }
            other => other,
        };

        match self.locks.check_central_claim(&resolved, Some(pid)) {
            Ok(()) => self.ok_json(serde_json::json!({"allowed": true})),
            Err(conflict) => {
                let sess_part = conflict
                    .session_name
                    .as_deref()
                    .map(|s| format!(", session {s}"))
                    .unwrap_or_default();
                let msg = format!(
                    "Central model already open in Revit {}, PID {}{}",
                    conflict.revit_year, conflict.instance_pid, sess_part
                );
                let mut err = RvtError::new(ErrorCode::CentralInUse, msg);
                err.details = serde_json::to_value(conflict).ok();
                self.error_response(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_host_report_external_tx(
        &self,
        pid: u32,
        token: String,
        doc_id: String,
        doc_path: Option<String>,
        central_identity: Option<String>,
        actor_kind: String,
        windows_user: String,
        transactions: Vec<TransactionChange>,
        doc_version_after: Option<String>,
    ) -> BrokerResponse {
        let (year, build) = {
            let mut map = self.instances.lock().unwrap();
            let Some(inst) = map.get_mut(&pid) else {
                return self.error_response(RvtError::new(
                    ErrorCode::InstanceNotFound,
                    format!("Instance PID {pid} not registered."),
                ));
            };
            if inst.token != token {
                return self.error_response(RvtError::new(
                    ErrorCode::InvalidRequest,
                    "Invalid host token.",
                ));
            }
            *inst.pending_human_by_doc.entry(doc_id.clone()).or_insert(0) +=
                transactions.len().max(1) as u32;
            (inst.summary.year, inst.summary.build.clone())
        };

        let (_, machine_name) = rvt_win32::current_user_and_machine();
        let entry_id = format!("h_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let agent_label = if actor_kind == "human" {
            format!("human:{windows_user}")
        } else {
            "other".to_string()
        };

        let _ = self.ledger.append_entry(NewLedgerEntry {
            entry_id: entry_id.clone(),
            kind: if actor_kind == "human" {
                "human_tx".into()
            } else {
                "other_tx".into()
            },
            timestamp: Utc::now(),
            session_id: None,
            agent_label,
            process_chain: vec!["Revit.exe".into()],
            windows_user,
            machine_name,
            instance_pid: pid,
            revit_year: year,
            revit_build: build,
            doc_id: Some(doc_id),
            doc_path,
            central_identity,
            doc_version_before: None,
            doc_version_after,
            script_source: None,
            title: transactions.first().map(|t| t.name.clone()),
            args_json: None,
            ok: true,
            result_json: None,
            error_json: None,
            lease_id: None,
            lease_mode: None,
            queued_ms: 0,
            duration_ms: 0,
            pinned: false,
            pin_reason: None,
            leaked_bytes: 0,
            transactions,
            sync_included: None,
        });

        self.ok_json(serde_json::json!({ "recorded": entry_id }))
    }

    async fn handle_instance_launch(
        &self,
        year: u16,
        hidden: bool,
        language: Option<String>,
        force: bool,
        wait_ready_secs: Option<u64>,
    ) -> BrokerResponse {
        let machine = self.machine_snapshot();
        if !force && machine.pressure >= PressureLevel::Yellow {
            let mut err = RvtError::new(
                ErrorCode::MemoryRefused,
                format!(
                    "Memory pressure is {:?} ({}% load, {:.1} GB avail); refusing launch without --force.",
                    machine.pressure, machine.memory_load_pct, machine.avail_gb
                ),
            );
            err.retry_after_secs = Some(20);
            return self.error_response(err);
        }

        let summary = match self.spawn_managed_revit(year, hidden, language.as_deref()).await {
            Ok(s) => s,
            Err(e) => return self.error_response(e),
        };

        if let Some(secs) = wait_ready_secs {
            if let Err(e) = self
                .wait_for_instance_ready(summary.pid, Duration::from_secs(secs.max(15)))
                .await
            {
                return self.error_response(e);
            }
            let latest = self
                .instances
                .lock()
                .unwrap()
                .get(&summary.pid)
                .map(|i| i.summary.clone())
                .unwrap_or(summary);
            return self.ok_json(serde_json::to_value(latest).unwrap_or_default());
        }

        self.ok_json(serde_json::to_value(summary).unwrap_or_default())
    }

    async fn wait_for_instance_ready(&self, pid: u32, max_wait: Duration) -> Result<(), RvtError> {
        let deadline = Instant::now() + max_wait;
        loop {
            let state_opt = {
                let map = self.instances.lock().unwrap();
                map.get(&pid)
                    .map(|i| (i.summary.state, i.summary.blocking_dialog.clone()))
            };
            match state_opt {
                Some((InstanceState::Ready | InstanceState::Idle, _)) => return Ok(()),
                Some((InstanceState::Blocked, dlg)) => {
                    return Err(RvtError::new(
                        ErrorCode::BlockedByDialog,
                        format!(
                            "Revit PID {pid} blocked during startup by dialog: {}",
                            dlg.unwrap_or_else(|| "unknown".into())
                        ),
                    ));
                }
                Some((InstanceState::Exited, _)) => {
                    return Err(RvtError::new(
                        ErrorCode::InstanceLost,
                        format!("Revit PID {pid} exited before becoming ready."),
                    ));
                }
                None => {
                    return Err(RvtError::new(
                        ErrorCode::InstanceLost,
                        format!("Revit PID {pid} is no longer tracked."),
                    ));
                }
                _ => {}
            }
            if !is_process_alive(pid) {
                return Err(RvtError::new(
                    ErrorCode::InstanceLost,
                    format!("Revit PID {pid} exited before becoming ready."),
                ));
            }
            if Instant::now() >= deadline {
                return Err(RvtError::new(
                    ErrorCode::InstanceUnresponsive,
                    format!(
                        "Timed out after {}s waiting for Revit PID {pid} to become ready.",
                        max_wait.as_secs()
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    fn resolve_instance_pid(&self, target: &str) -> Option<u32> {
        let trimmed = target.trim();
        if let Ok(pid) = trimmed.parse::<u32>() {
            return Some(pid);
        }
        let map = self.instances.lock().unwrap();
        if let Some(pid_str) = trimmed.strip_prefix("pid:") {
            if let Ok(pid) = pid_str.parse::<u32>() {
                return Some(pid);
            }
        }
        if let Some(yr_str) = trimmed.strip_prefix('@') {
            if let Ok(yr) = yr_str.parse::<u16>() {
                return map
                    .values()
                    .find(|i| i.summary.year == yr && i.summary.state != InstanceState::Exited)
                    .map(|i| i.summary.pid);
            }
        }
        map.values()
            .find(|i| i.summary.instance_id.eq_ignore_ascii_case(trimmed))
            .map(|i| i.summary.pid)
    }

    async fn spawn_managed_revit(
        &self,
        year: u16,
        hidden: bool,
        language: Option<&str>,
    ) -> Result<InstanceSummary, RvtError> {
        let installs = discover_revit_installs(self.config.addins_root_override.as_deref());
        let Some(install) = installs.into_iter().find(|i| i.year == year) else {
            return Err(RvtError::new(
                ErrorCode::InstanceNotFound,
                format!("Revit {year} is not installed on this workstation."),
            ));
        };

        let instance_id = format!("managed_{year}_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let token = generate_token();

        let mut args = vec!["/nosplash".to_string()];
        if hidden {
            args.push("/runhidden".to_string());
        }
        if let Some(lang) = language {
            args.push("/language".to_string());
            args.push(lang.to_string());
        }
        let envs = vec![
            ("RVT_INSTANCE_ID".to_string(), instance_id.clone()),
            ("RVT_TOKEN".to_string(), token.clone()),
            ("RVT_BROKER_PIPE".to_string(), self.config.broker_pipe.clone()),
            (
                "RVT_HOME".to_string(),
                self.config.rvt_home.to_string_lossy().into_owned(),
            ),
        ];

        let pid = rvt_win32::spawn_detached_no_inherit(
            std::path::Path::new(&install.revit_exe),
            &args,
            &envs,
            false,
        )
        .map_err(|e| {
            RvtError::new(
                ErrorCode::InternalError,
                format!("Failed to launch {}: {e}", install.revit_exe),
            )
        })?;
        let now = Utc::now();
        let summary = InstanceSummary {
            instance_id: instance_id.clone(),
            pid,
            year,
            experimental: install.experimental,
            build: install.revit_api_version,
            managed: true,
            state: InstanceState::Launching,
            pipe_name: rvt_protocol::host_pipe_name(pid),
            started_at: now,
            last_heartbeat: now,
            current_run_id: None,
            current_holder: None,
            current_task: None,
            blocking_dialog: None,
            recycle_pending: false,
            documents: Vec::new(),
            metrics: InstanceMetrics::default(),
        };

        self.instances.lock().unwrap().insert(
            pid,
            TrackedInstance {
                summary: summary.clone(),
                token,
                revit_dir: Some(install.install_dir),
                target_tfm: install.target_tfm,
                exec_slot: Arc::new(AsyncMutex::new(())),
                pending_runs_by_doc: HashMap::new(),
                pending_human_by_doc: HashMap::new(),
                last_used: now,
            },
        );
        self.sync_overlay();

        Ok(summary)
    }

    async fn handle_instance_recycle(&self, pid: u32) -> BrokerResponse {
        let info = {
            let map = self.instances.lock().unwrap();
            map.get(&pid).map(|i| (i.summary.managed, i.summary.year))
        };
        let Some((managed, year)) = info else {
            return self.error_response(RvtError::new(
                ErrorCode::InstanceNotFound,
                format!("Instance PID {pid} not found."),
            ));
        };
        if !managed {
            return self.error_response(RvtError::new(
                ErrorCode::InvalidRequest,
                format!("Refusing to recycle attached human-launched Revit instance PID {pid}."),
            ));
        }

        if let Err(e) = self.stop_managed_instance(pid, false).await {
            return self.error_response(e);
        }
        match self.spawn_managed_revit(year, true, None).await {
            Ok(new_inst) => self.ok_json(serde_json::json!({
                "recycled_pid": pid,
                "new_instance": new_inst
            })),
            Err(e) => self.error_response(e),
        }
    }

    async fn stop_managed_instance(&self, pid: u32, force: bool) -> Result<serde_json::Value, RvtError> {
        let (managed, pipe_name, token, has_unsaved, state) = {
            let map = self.instances.lock().unwrap();
            let Some(inst) = map.get(&pid) else {
                return Err(RvtError::new(
                    ErrorCode::InstanceNotFound,
                    format!("Instance PID {pid} not found."),
                ));
            };
            let unsaved = inst.summary.documents.iter().any(|d| d.is_modified);
            (
                inst.summary.managed,
                inst.summary.pipe_name.clone(),
                inst.token.clone(),
                unsaved,
                inst.summary.state,
            )
        };

        if !managed {
            return Err(RvtError::new(
                ErrorCode::InvalidRequest,
                format!("Broker never closes a human-launched attached Revit instance (PID {pid})."),
            ));
        }

        let unhealthy = matches!(
            state,
            InstanceState::Blocked | InstanceState::Unresponsive | InstanceState::Quarantined
        );
        if has_unsaved && !force && !unhealthy {
            return Err(RvtError::new(
                ErrorCode::InvalidRequest,
                format!("Managed instance PID {pid} has unsaved changes; pass --force to stop."),
            ));
        }

        if !unhealthy && is_process_alive(pid) {
            let _ = send_host_request(
                &pipe_name,
                &HostRequest {
                    request_id: Uuid::new_v4().simple().to_string(),
                    token,
                    command: HostCommand::Shutdown,
                },
                Duration::from_secs(3),
            )
            .await;

            let grace_ms = if force { 1500 } else { 6000 };
            let deadline = Instant::now() + Duration::from_millis(grace_ms);
            while Instant::now() < deadline && is_process_alive(pid) {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let mut terminated_forcefully = false;
        if is_process_alive(pid) && (force || unhealthy) {
            let gone = terminate_process_force(pid).map_err(|e| {
                RvtError::new(
                    ErrorCode::InternalError,
                    format!("Failed to terminate Revit PID {pid}: {e}"),
                )
            })?;
            terminated_forcefully = true;
            if !gone {
                return Err(RvtError::new(
                    ErrorCode::InternalError,
                    format!("Revit PID {pid} is still alive after TerminateProcess."),
                ));
            }
        }

        self.locks.release_central_claims_for_pid(pid);
        self.instances.lock().unwrap().remove(&pid);
        self.sync_overlay();
        Ok(serde_json::json!({
            "stopped_pid": pid,
            "forced": terminated_forcefully,
            "alive": is_process_alive(pid)
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_open(
        &self,
        caller: &CallerContext,
        model_path: String,
        ui: bool,
        detach: bool,
        readonly: bool,
        allow_upgrade: bool,
        requested_year: Option<u16>,
        wait_secs: u64,
    ) -> BrokerResponse {
        let norm_path = normalize_file_path(&model_path);

        if let Some((pid, doc)) = self.find_doc_instance(&norm_path) {
            let inst_ref = self.instance_ref(pid);
            let mut resp = self.ok_json(serde_json::to_value(&doc).unwrap_or_default());
            resp.instance = inst_ref;
            resp.doc = Some(DocRef {
                id: doc.id,
                path: doc.path,
                central: doc.central,
            });
            return resp;
        }

        let file_info = if Path::new(&model_path).exists() {
            inspect_rvt_file(&model_path).ok()
        } else {
            None
        };

        let file_year = file_info.as_ref().and_then(|i| i.saved_in_year);
        let file_size = file_info.as_ref().map(|i| i.file_size_bytes).unwrap_or(0);

        if let (Some(fy), Some(ry)) = (file_year, requested_year) {
            if ry < fy {
                return self.error_response(RvtError::new(
                    ErrorCode::VersionMismatch,
                    format!("Model was saved in Revit {fy}, cannot open in older Revit {ry}."),
                ));
            }
            if ry > fy && !allow_upgrade {
                return self.error_response(RvtError::new(
                    ErrorCode::VersionMismatch,
                    format!("Model was saved in Revit {fy}, requested Revit {ry}; pass --allow-upgrade to upgrade."),
                ));
            }
        }

        let target_year = requested_year.or(file_year).unwrap_or(2024);

        let central_id = if !detach {
            file_info
                .as_ref()
                .and_then(|i| central_identity_from_info(i, resolve_unc_path))
        } else {
            None
        };

        if let Some(ref cid) = central_id {
            if let Err(conflict) = self.locks.check_central_claim(cid, None) {
                let mut err = RvtError::new(
                    ErrorCode::CentralInUse,
                    format!(
                        "Central model already open in Revit {}, PID {} (doc {}). Route requests there or pass --detach.",
                        conflict.revit_year, conflict.instance_pid, conflict.doc_id
                    ),
                );
                err.details = serde_json::to_value(conflict).ok();
                return self.error_response(err);
            }
        }

        let chosen_pid = self.pick_instance_for_open(target_year, allow_upgrade);

        let launching_new = chosen_pid.is_none();
        if let Err(mem_err) = self.check_admission(&norm_path, target_year, file_size, launching_new) {
            return self.error_response(mem_err);
        }

        let pid = match chosen_pid {
            Some(p) => p,
            None => {
                let spawned = match self.spawn_managed_revit(target_year, !ui, None).await {
                    Ok(inst) => inst,
                    Err(e) => return self.error_response(e),
                };
                if let Err(e) = self
                    .wait_for_instance_ready(spawned.pid, Duration::from_secs(wait_secs.max(120)))
                    .await
                {
                    return self.error_response(e);
                }
                spawned.pid
            }
        };

        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));
        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &norm_path,
                Some(pid),
                &sid,
                &caller.agent_label,
                LeaseMode::Lifecycle,
                false,
                120,
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let held_start = Instant::now();
        let host_res = self
            .send_to_instance(
                pid,
                HostCommand::OpenDocument {
                    path: model_path.clone(),
                    ui,
                    detach,
                    readonly,
                },
                Duration::from_secs(wait_secs.max(120)),
            )
            .await;

        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        match host_res {
            Ok(hr) if hr.ok => {
                let opened_doc: Option<DocumentSummary> = hr
                    .result
                    .as_ref()
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                if let Some(ref d) = opened_doc {
                    if !detach {
                        let cid_to_claim = d
                            .central_identity
                            .as_ref()
                            .map(resolve_central_identity)
                            .or(central_id);
                        if let Some(cid) = cid_to_claim {
                            let sname = caller
                                .session_id
                                .as_deref()
                                .and_then(|s| self.locks.get_session(s))
                                .map(|s| s.name);
                            let _ = self.locks.claim_central(
                                &cid,
                                pid,
                                target_year,
                                sname,
                                d.id.clone(),
                            );
                        }
                    }
                    if let Ok(m) = sample_process_metrics(pid) {
                        let _ = self.ledger.record_model_memory(
                            &norm_path,
                            target_year,
                            m.private_bytes,
                            file_size,
                        );
                    }
                }

                let mut resp = self.ok_json(hr.result.unwrap_or_default());
                resp.instance = self.instance_ref(pid);
                if let Some(d) = opened_doc {
                    resp.doc = Some(DocRef {
                        id: d.id,
                        path: d.path,
                        central: d.central,
                    });
                }
                resp.lease = Some(LeaseSummary {
                    id: lease.lease_id,
                    mode: lease.mode,
                    waited_ms,
                    held_ms: held_start.elapsed().as_millis() as u64,
                });
                resp
            }
            Ok(hr) => self.error_response(RvtError::new(
                hr.error_code.unwrap_or(ErrorCode::InternalError),
                hr.error_message.unwrap_or_else(|| "Open failed.".into()),
            )),
            Err(e) => self.error_response(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_run(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        source: String,
        snippet_mode: bool,
        title: Option<String>,
        args: Option<serde_json::Value>,
        timeout_secs: u64,
        dry_run: bool,
        read_only: bool,
        no_tx_group: bool,
        wait_secs: u64,
    ) -> BrokerResponse {
        let machine = self.machine_snapshot();
        if !read_only && !dry_run && machine.pressure == PressureLevel::Critical {
            let mut err = RvtError::new(
                ErrorCode::MemoryRefused,
                "Machine memory is Critical; refusing write run.",
            );
            err.retry_after_secs = Some(15);
            return self.error_response(err);
        }

        let Some((pid, doc_summary)) = self.find_doc_or_instance_target(&doc_ref) else {
            return self.error_response(RvtError::new(
                ErrorCode::DocumentNotFound,
                format!("Document or instance target '{doc_ref}' is not open in any tracked Revit instance."),
            ));
        };

        let (year, build, managed, revit_dir, target_tfm) = {
            let map = self.instances.lock().unwrap();
            let Some(inst) = map.get(&pid) else {
                return self.error_response(RvtError::new(
                    ErrorCode::InstanceNotFound,
                    format!("Instance PID {pid} lost."),
                ));
            };
            if inst.summary.state == InstanceState::Blocked {
                let mut err = RvtError::new(
                    ErrorCode::BlockedByDialog,
                    format!(
                        "blocked_by_dialog: {}",
                        inst.summary
                            .blocking_dialog
                            .as_deref()
                            .unwrap_or("Unknown Dialog")
                    ),
                );
                err.dialog_title = inst.summary.blocking_dialog.clone();
                return self.error_response(err);
            }
            if matches!(
                inst.summary.state,
                InstanceState::Unresponsive | InstanceState::Quarantined
            ) {
                return self.error_response(RvtError::new(
                    ErrorCode::InstanceUnresponsive,
                    format!("Instance PID {pid} is {:?}.", inst.summary.state),
                ));
            }
            (
                inst.summary.year,
                inst.summary.build.clone(),
                inst.summary.managed,
                inst.revit_dir.clone(),
                inst.target_tfm.clone(),
            )
        };

        let Some(ref compiler) = self.compiler else {
            return self.error_response(RvtError::new(
                ErrorCode::InternalError,
                "rvtc compile server is not configured or not found.",
            ));
        };

        let runtime_dll = self
            .config
            .runtime_dll_for_year(year, &target_tfm)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let prior_session_bytes = caller
            .session_id
            .as_deref()
            .and_then(|s| self.session_assemblies.lock().unwrap().get(s).cloned())
            .unwrap_or_default();

        let compile_resp = match compiler
            .compile(&CompileRequest {
                request_id: Uuid::new_v4().simple().to_string(),
                source: source.clone(),
                revit_year: year,
                target_tfm: target_tfm.clone(),
                revit_dir,
                runtime_dll_path: runtime_dll,
                snippet_mode,
                run_and_collect_checks: rvt_protocol::uses_net_framework(year),
                session_assembly_bytes_b64: prior_session_bytes,
            })
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return self.error_response(RvtError::new(
                    ErrorCode::InternalError,
                    format!("Compile server error: {e}"),
                ))
            }
        };

        if !compile_resp.ok {
            let mut err = RvtError::new(ErrorCode::CompileError, "C# script failed to compile.");
            err.diagnostics = Some(compile_resp.diagnostics);
            return self.error_response(err);
        }

        let asm_b64 = compile_resp.assembly_bytes_b64.unwrap_or_default();
        let content_hash = compile_resp.content_hash.unwrap_or_default();
        let entry_type = compile_resp.entry_type.unwrap_or_default();

        let doc_lock_key = doc_summary
            .normalized_path
            .clone()
            .unwrap_or_else(|| doc_summary.id.clone());
        let mode = if read_only || dry_run {
            LeaseMode::Read
        } else {
            LeaseMode::Write
        };
        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));

        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &doc_lock_key,
                Some(pid),
                &sid,
                &caller.agent_label,
                mode,
                false,
                timeout_secs.max(60),
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let run_id = format!("r_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let run_title = title.unwrap_or_else(|| "run".to_string());
        let held_start = Instant::now();

        let host_res = self
            .send_to_instance(
                pid,
                HostCommand::ExecuteScript {
                    run_id: run_id.clone(),
                    session_id: caller.session_id.clone().unwrap_or_default(),
                    agent_label: caller.agent_label.clone(),
                    title: run_title.clone(),
                    doc_id: doc_summary.id.clone(),
                    content_hash,
                    assembly_bytes_b64: asm_b64.clone(),
                    entry_type,
                    requires_fallback_load: compile_resp.requires_fallback_load,
                    args_json: args.clone(),
                    dry_run,
                    read_only,
                    no_tx_group,
                    lease_id: Some(lease.lease_id.clone()),
                    lease_mode: Some(lease.mode),
                },
                Duration::from_secs(timeout_secs.max(10)),
            )
            .await;

        let held_ms = held_start.elapsed().as_millis() as u64;
        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        let hr = match host_res {
            Ok(hr) => hr,
            Err(e) => {
                if e.code == ErrorCode::InstanceUnresponsive {
                    let mut map = self.instances.lock().unwrap();
                    if let Some(inst) = map.get_mut(&pid) {
                        inst.summary.state = InstanceState::Quarantined;
                    }
                }
                return self.error_response(e);
            }
        };

        if hr.ok {
            if let Some(ref s) = caller.session_id {
                self.session_assemblies
                    .lock()
                    .unwrap()
                    .entry(s.clone())
                    .or_default()
                    .push(asm_b64);
            }
        }

        let mut counts = ChangeCounts::default();
        for tx in &hr.transactions {
            counts.added += tx.added.len();
            counts.modified += tx.modified.len();
            counts.deleted += tx.deleted.len();
        }

        if hr.ok && !dry_run && (counts.added + counts.modified + counts.deleted > 0) {
            let mut map = self.instances.lock().unwrap();
            if let Some(inst) = map.get_mut(&pid) {
                inst.pending_runs_by_doc
                    .entry(doc_summary.id.clone())
                    .or_default()
                    .push(run_id.clone());
            }
        }

        let _ = self.ledger.append_entry(NewLedgerEntry {
            entry_id: run_id.clone(),
            kind: "run".to_string(),
            timestamp: Utc::now(),
            session_id: caller.session_id.clone(),
            agent_label: caller.agent_label.clone(),
            process_chain: caller.process_chain.clone(),
            windows_user: caller.windows_user.clone(),
            machine_name: caller.machine_name.clone(),
            instance_pid: pid,
            revit_year: year,
            revit_build: build,
            doc_id: Some(doc_summary.id.clone()),
            doc_path: doc_summary.path.clone(),
            central_identity: doc_summary.central.clone(),
            doc_version_before: hr.doc_version_before,
            doc_version_after: hr.doc_version_after,
            script_source: Some(source),
            title: Some(run_title),
            args_json: args,
            ok: hr.ok,
            result_json: hr.result.clone(),
            error_json: if hr.ok {
                None
            } else {
                Some(serde_json::json!({
                    "code": hr.error_code,
                    "message": hr.error_message
                }))
            },
            lease_id: Some(lease.lease_id.clone()),
            lease_mode: Some(lease.mode),
            queued_ms: waited_ms,
            duration_ms: held_ms,
            pinned: hr.pinned,
            pin_reason: hr.pin_reason,
            leaked_bytes: hr.leaked_bytes,
            transactions: hr.transactions,
            sync_included: None,
        });

        BrokerResponse {
            ok: hr.ok,
            run_id: Some(run_id),
            instance: Some(InstanceRef { pid, year, managed }),
            doc: Some(DocRef {
                id: doc_summary.id,
                path: doc_summary.path,
                central: doc_summary.central,
            }),
            lease: Some(LeaseSummary {
                id: lease.lease_id,
                mode: lease.mode,
                waited_ms,
                held_ms,
            }),
            changes: Some(counts),
            sync_included: None,
            result: hr.result,
            error: if hr.ok {
                None
            } else {
                Some(RvtError::new(
                    hr.error_code.unwrap_or(ErrorCode::ScriptError),
                    hr.error_message.unwrap_or_else(|| "Script threw an exception.".into()),
                ))
            },
            machine: self.machine_snapshot(),
        }
    }

    async fn handle_query(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        category: String,
        params: Vec<String>,
        limit: Option<usize>,
        wait_secs: u64,
    ) -> BrokerResponse {
        let Some((pid, doc_summary)) = self.find_doc_instance(&doc_ref) else {
            return self.error_response(RvtError::new(
                ErrorCode::DocumentNotFound,
                format!("Document '{doc_ref}' is not open."),
            ));
        };
        let doc_key = doc_summary
            .normalized_path
            .clone()
            .unwrap_or_else(|| doc_summary.id.clone());
        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));

        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &doc_key,
                Some(pid),
                &sid,
                &caller.agent_label,
                LeaseMode::Read,
                false,
                60,
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let held_start = Instant::now();
        let res = self
            .send_to_instance(
                pid,
                HostCommand::QueryElements {
                    doc_id: doc_summary.id.clone(),
                    category,
                    params,
                    limit,
                },
                Duration::from_secs(60),
            )
            .await;
        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        match res {
            Ok(hr) if hr.ok => {
                let mut resp = self.ok_json(hr.result.unwrap_or_default());
                resp.instance = self.instance_ref(pid);
                resp.doc = Some(DocRef {
                    id: doc_summary.id,
                    path: doc_summary.path,
                    central: doc_summary.central,
                });
                resp.lease = Some(LeaseSummary {
                    id: lease.lease_id,
                    mode: lease.mode,
                    waited_ms,
                    held_ms: held_start.elapsed().as_millis() as u64,
                });
                resp
            }
            Ok(hr) => self.error_response(RvtError::new(
                hr.error_code.unwrap_or(ErrorCode::InternalError),
                hr.error_message.unwrap_or_else(|| "Query failed.".into()),
            )),
            Err(e) => self.error_response(e),
        }
    }

    async fn handle_screenshot(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        view: Option<String>,
        out_path: Option<String>,
        width: u32,
        isolate_ids: Vec<String>,
        section_box: bool,
        wait_secs: u64,
    ) -> BrokerResponse {
        let Some((pid, doc_summary)) = self.find_doc_instance(&doc_ref) else {
            return self.error_response(RvtError::new(
                ErrorCode::DocumentNotFound,
                format!("Document '{doc_ref}' is not open."),
            ));
        };
        let doc_key = doc_summary
            .normalized_path
            .clone()
            .unwrap_or_else(|| doc_summary.id.clone());
        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));

        let lease_mode = if isolate_ids.is_empty() {
            LeaseMode::Read
        } else {
            LeaseMode::Write
        };

        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &doc_key,
                Some(pid),
                &sid,
                &caller.agent_label,
                lease_mode,
                false,
                90,
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let target_out = out_path.unwrap_or_else(|| {
            let safe_doc: String = doc_summary
                .title
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect();
            let safe_view: String = view
                .as_deref()
                .unwrap_or("view")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .collect();
            let ts = Utc::now().format("%Y%m%d_%H%M%S");
            self.config
                .rvt_home
                .join("screenshots")
                .join(format!("{safe_doc}_{safe_view}_{ts}.png"))
                .to_string_lossy()
                .into_owned()
        });

        let held_start = Instant::now();
        let res = self
            .send_to_instance(
                pid,
                HostCommand::ExportViewImage {
                    doc_id: doc_summary.id.clone(),
                    view_ref: view,
                    out_path: target_out,
                    pixel_size: width.clamp(256, 8192),
                    isolate_ids,
                    section_box,
                },
                Duration::from_secs(90),
            )
            .await;

        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        match res {
            Ok(hr) if hr.ok => {
                let mut resp = self.ok_json(hr.result.unwrap_or_default());
                resp.instance = self.instance_ref(pid);
                resp.doc = Some(DocRef {
                    id: doc_summary.id,
                    path: doc_summary.path,
                    central: doc_summary.central,
                });
                resp.lease = Some(LeaseSummary {
                    id: lease.lease_id,
                    mode: lease.mode,
                    waited_ms,
                    held_ms: held_start.elapsed().as_millis() as u64,
                });
                resp
            }
            Ok(hr) => self.error_response(RvtError::new(
                hr.error_code.unwrap_or(ErrorCode::InternalError),
                hr.error_message
                    .unwrap_or_else(|| "Screenshot export failed.".into()),
            )),
            Err(e) => self.error_response(e),
        }
    }

    fn handle_overlay(
        &self,
        position: Option<PillPosition>,
        preview_secs: Option<u64>,
    ) -> BrokerResponse {
        let mut config_path = config::user_config_path(&self.config.rvt_home);
        if let Some(pos) = position {
            *self.pill_position.lock().unwrap() = pos;
            if let Ok(p) = config::save_pill_position(&self.config.rvt_home, pos) {
                config_path = p;
            }
        }
        let preview_until = preview_secs.map(|secs| Utc::now() + chrono::Duration::seconds(secs as i64));
        if preview_until.is_some() {
            *self.overlay_preview_until.lock().unwrap() = preview_until;
        }
        self.sync_overlay();

        let current_pos = *self.pill_position.lock().unwrap();
        let snap = self.build_overlay_snapshot();
        self.ok_json(serde_json::json!({
            "position": current_pos,
            "visible": snap.visible && current_pos != PillPosition::Off,
            "active_instances": snap.active_instances,
            "headline": snap.headline,
            "detail": snap.detail,
            "config_path": config_path.to_string_lossy(),
            "preview_until": preview_until,
        }))
    }

    fn build_overlay_snapshot(&self) -> OverlaySnapshot {
        let pos = *self.pill_position.lock().unwrap();
        let machine = self.machine_snapshot();
        let now = Utc::now();
        let preview_active = self
            .overlay_preview_until
            .lock()
            .unwrap()
            .map(|until| now < until)
            .unwrap_or(false);

        let instances = self.instances.lock().unwrap();
        let active: Vec<&TrackedInstance> = instances
            .values()
            .filter(|i| i.summary.state != InstanceState::Exited)
            .collect();

        if active.is_empty() {
            return OverlaySnapshot {
                position: pos,
                visible: preview_active,
                busy: preview_active,
                blocked: false,
                pressure_warn: machine.pressure >= PressureLevel::Yellow,
                headline: format!("Revit activity pill ({})", pos.as_str()),
                detail: "Preview active · right-click to change position".to_string(),
                active_instances: 0,
                managed_pids: Vec::new(),
            };
        }

        let managed_pids: Vec<u32> = active
            .iter()
            .filter(|i| i.summary.managed)
            .map(|i| i.summary.pid)
            .collect();
        let total_mem_gb: f64 = active
            .iter()
            .map(|i| i.summary.metrics.working_set_bytes.max(i.summary.metrics.private_bytes) as f64)
            .sum::<f64>()
            / (1024.0 * 1024.0 * 1024.0);
        let busy = active
            .iter()
            .any(|i| matches!(i.summary.state, InstanceState::Busy | InstanceState::Launching));
        let blocked_inst = active
            .iter()
            .find(|i| i.summary.state == InstanceState::Blocked || i.summary.blocking_dialog.is_some());
        let pressure_warn = machine.pressure >= PressureLevel::Yellow;

        let headline = if active.len() == 1 {
            let i = active[0];
            let mode = if i.summary.managed { "hidden" } else { "attached" };
            if total_mem_gb >= 0.05 {
                format!("Revit {} {} · {:.1} GB", i.summary.year, mode, total_mem_gb)
            } else {
                format!("Revit {} {}", i.summary.year, mode)
            }
        } else {
            format!("{} Revit instances · {:.1} GB", active.len(), total_mem_gb)
        };

        let detail = if let Some(bi) = blocked_inst {
            format!(
                "Blocked: {}",
                bi.summary
                    .blocking_dialog
                    .as_deref()
                    .unwrap_or("dialog waiting")
            )
        } else if let Some(task) = active.iter().find_map(|i| i.summary.current_task.as_deref()) {
            task.to_string()
        } else if active.iter().any(|i| i.summary.state == InstanceState::Launching) {
            "Starting Revit in background...".to_string()
        } else {
            let total_docs: usize = active.iter().map(|i| i.summary.documents.len()).sum();
            match total_docs {
                0 => "Ready · no models open".to_string(),
                1 => {
                    let title = active
                        .iter()
                        .flat_map(|i| i.summary.documents.iter())
                        .next()
                        .map(|d| d.title.as_str())
                        .unwrap_or("1 model");
                    format!("Ready · {title}")
                }
                n => format!("Ready · {n} models open"),
            }
        };

        OverlaySnapshot {
            position: pos,
            visible: true,
            busy,
            blocked: blocked_inst.is_some(),
            pressure_warn,
            headline,
            detail,
            active_instances: active.len(),
            managed_pids,
        }
    }

    fn sync_overlay(&self) {
        let snap = self.build_overlay_snapshot();
        if let Some(ref handle) = *self.overlay.lock().unwrap() {
            handle.update(snap);
        }
    }

    async fn handle_save(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        preview_view: Option<String>,
        wait_secs: u64,
    ) -> BrokerResponse {
        self.handle_save_or_sync(caller, doc_ref, false, None, false, preview_view, wait_secs)
            .await
    }

    async fn handle_sync(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        comment: Option<String>,
        compact: bool,
        wait_secs: u64,
    ) -> BrokerResponse {
        self.handle_save_or_sync(caller, doc_ref, true, comment, compact, None, wait_secs)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_save_or_sync(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        is_sync: bool,
        comment: Option<String>,
        compact: bool,
        preview_view: Option<String>,
        wait_secs: u64,
    ) -> BrokerResponse {
        let Some((pid, doc_summary)) = self.find_doc_instance(&doc_ref) else {
            return self.error_response(RvtError::new(
                ErrorCode::DocumentNotFound,
                format!("Document '{doc_ref}' is not open."),
            ));
        };
        let doc_key = doc_summary
            .normalized_path
            .clone()
            .unwrap_or_else(|| doc_summary.id.clone());
        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));

        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &doc_key,
                Some(pid),
                &sid,
                &caller.agent_label,
                LeaseMode::Lifecycle,
                false,
                180,
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let held_start = Instant::now();
        let cmd = if is_sync {
            HostCommand::SyncDocument {
                doc_id: doc_summary.id.clone(),
                comment: comment.clone(),
                compact,
            }
        } else {
            HostCommand::SaveDocument {
                doc_id: doc_summary.id.clone(),
                preview_view,
            }
        };

        let res = self
            .send_to_instance(pid, cmd, Duration::from_secs(300))
            .await;
        let held_ms = held_start.elapsed().as_millis() as u64;
        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        let hr = match res {
            Ok(h) if h.ok => h,
            Ok(h) => {
                return self.error_response(RvtError::new(
                    h.error_code.unwrap_or(ErrorCode::InternalError),
                    h.error_message.unwrap_or_else(|| "Save/sync failed.".into()),
                ))
            }
            Err(e) => return self.error_response(e),
        };

        let (year, build, sync_inc) = {
            let mut map = self.instances.lock().unwrap();
            let mut inst = map.get_mut(&pid);
            let run_ids = inst
                .as_mut()
                .and_then(|i| i.pending_runs_by_doc.remove(&doc_summary.id))
                .unwrap_or_default();
            let human_txs = inst
                .as_mut()
                .and_then(|i| i.pending_human_by_doc.remove(&doc_summary.id))
                .unwrap_or(0);
            let yr = inst.as_ref().map(|i| i.summary.year).unwrap_or(2024);
            let bld = inst.as_ref().and_then(|i| i.summary.build.clone());
            (
                yr,
                bld,
                SyncIncluded {
                    agent_runs: run_ids.len() as u32,
                    human_transactions: human_txs,
                    run_ids,
                },
            )
        };

        let entry_id = format!(
            "{}_{}",
            if is_sync { "sync" } else { "save" },
            &Uuid::new_v4().simple().to_string()[..8]
        );

        let _ = self.ledger.append_entry(NewLedgerEntry {
            entry_id: entry_id.clone(),
            kind: if is_sync { "sync".into() } else { "save".into() },
            timestamp: Utc::now(),
            session_id: caller.session_id.clone(),
            agent_label: caller.agent_label.clone(),
            process_chain: caller.process_chain.clone(),
            windows_user: caller.windows_user.clone(),
            machine_name: caller.machine_name.clone(),
            instance_pid: pid,
            revit_year: year,
            revit_build: build,
            doc_id: Some(doc_summary.id.clone()),
            doc_path: doc_summary.path.clone(),
            central_identity: doc_summary.central.clone(),
            doc_version_before: hr.doc_version_before,
            doc_version_after: hr.doc_version_after,
            script_source: None,
            title: comment,
            args_json: None,
            ok: true,
            result_json: hr.result.clone(),
            error_json: None,
            lease_id: Some(lease.lease_id.clone()),
            lease_mode: Some(lease.mode),
            queued_ms: waited_ms,
            duration_ms: held_ms,
            pinned: false,
            pin_reason: None,
            leaked_bytes: 0,
            transactions: Vec::new(),
            sync_included: Some(sync_inc.clone()),
        });

        let mut resp = self.ok_json(hr.result.unwrap_or_default());
        resp.run_id = Some(entry_id);
        resp.instance = self.instance_ref(pid);
        resp.doc = Some(DocRef {
            id: doc_summary.id,
            path: doc_summary.path,
            central: doc_summary.central,
        });
        resp.lease = Some(LeaseSummary {
            id: lease.lease_id,
            mode: lease.mode,
            waited_ms,
            held_ms,
        });
        resp.sync_included = Some(sync_inc);
        resp
    }

    async fn handle_close(
        &self,
        caller: &CallerContext,
        doc_ref: String,
        save: bool,
        wait_secs: u64,
    ) -> BrokerResponse {
        let Some((pid, doc_summary)) = self.find_doc_instance(&doc_ref) else {
            return self.error_response(RvtError::new(
                ErrorCode::DocumentNotFound,
                format!("Document '{doc_ref}' is not open."),
            ));
        };
        let doc_key = doc_summary
            .normalized_path
            .clone()
            .unwrap_or_else(|| doc_summary.id.clone());
        let sid = caller
            .session_id
            .clone()
            .unwrap_or_else(|| format!("ephemeral_{}", caller.caller_pid));

        let (lease, reentrant, waited_ms) = match self
            .locks
            .acquire_lease(
                &doc_key,
                Some(pid),
                &sid,
                &caller.agent_label,
                LeaseMode::Lifecycle,
                false,
                60,
                wait_secs,
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return self.error_response(e),
        };

        let held_start = Instant::now();
        let res = self
            .send_to_instance(
                pid,
                HostCommand::CloseDocument {
                    doc_id: doc_summary.id.clone(),
                    save,
                },
                Duration::from_secs(60),
            )
            .await;
        if !reentrant {
            self.locks.release_lease(&lease.lease_id);
        }

        match res {
            Ok(hr) if hr.ok => {
                self.locks.release_central_claim_for_doc(pid, &doc_summary.id);
                let mut resp = self.ok_json(hr.result.unwrap_or_default());
                resp.instance = self.instance_ref(pid);
                resp.lease = Some(LeaseSummary {
                    id: lease.lease_id,
                    mode: lease.mode,
                    waited_ms,
                    held_ms: held_start.elapsed().as_millis() as u64,
                });
                resp
            }
            Ok(hr) => self.error_response(RvtError::new(
                hr.error_code.unwrap_or(ErrorCode::InternalError),
                hr.error_message.unwrap_or_else(|| "Close failed.".into()),
            )),
            Err(e) => self.error_response(e),
        }
    }

    fn find_doc_or_instance_target(&self, doc_ref: &str) -> Option<(u32, DocumentSummary)> {
        if let Some(found) = self.find_doc_instance(doc_ref) {
            return Some(found);
        }
        let trimmed = doc_ref.trim();
        let target_pid = if let Some(pid_str) = trimmed.strip_prefix("pid:") {
            pid_str.parse::<u32>().ok().and_then(|p| {
                let map = self.instances.lock().unwrap();
                map.get(&p)
                    .filter(|i| i.summary.state != InstanceState::Exited)
                    .map(|_| p)
            })
        } else if let Some(yr_str) = trimmed.strip_prefix('@') {
            yr_str.parse::<u16>().ok().and_then(|yr| {
                let map = self.instances.lock().unwrap();
                map.values()
                    .find(|i| i.summary.year == yr && i.summary.state != InstanceState::Exited)
                    .map(|i| i.summary.pid)
            })
        } else {
            None
        }?;

        Some((
            target_pid,
            DocumentSummary {
                id: format!("pid:{target_pid}"),
                title: "<no-document>".to_string(),
                path: None,
                normalized_path: None,
                central: None,
                central_identity: None,
                is_workshared: false,
                is_detached: false,
                is_readonly: false,
                is_background: true,
                is_modified: false,
                version_guid: None,
                pending_agent_runs: 0,
                pending_human_transactions: 0,
            },
        ))
    }

    fn find_doc_instance(&self, doc_ref: &str) -> Option<(u32, DocumentSummary)> {
        let needle = normalize_file_path(doc_ref).to_ascii_lowercase();
        let map = self.instances.lock().unwrap();
        for inst in map.values() {
            if inst.summary.state == InstanceState::Exited {
                continue;
            }
            for d in &inst.summary.documents {
                if d.id.eq_ignore_ascii_case(doc_ref)
                    || d.title.eq_ignore_ascii_case(doc_ref)
                    || d.path
                        .as_deref()
                        .map(|p| normalize_file_path(p).to_ascii_lowercase() == needle)
                        .unwrap_or(false)
                    || d.normalized_path
                        .as_deref()
                        .map(|p| p.to_ascii_lowercase() == needle)
                        .unwrap_or(false)
                {
                    return Some((inst.summary.pid, d.clone()));
                }
            }
        }
        None
    }

    fn pick_instance_for_open(&self, target_year: u16, allow_upgrade: bool) -> Option<u32> {
        let map = self.instances.lock().unwrap();
        let mut candidates: Vec<&TrackedInstance> = map
            .values()
            .filter(|i| {
                let year_ok = i.summary.year == target_year
                    || (allow_upgrade && i.summary.year > target_year);
                year_ok
                    && matches!(i.summary.state, InstanceState::Ready | InstanceState::Idle)
                    && !i.summary.recycle_pending
            })
            .collect();
        candidates.sort_by_key(|i| (!i.summary.managed, i.summary.documents.len()));
        candidates.first().map(|i| i.summary.pid)
    }

    fn check_admission(
        &self,
        model_key: &str,
        year: u16,
        file_size: u64,
        launching_new: bool,
    ) -> Result<(), RvtError> {
        let m = self.machine_snapshot();
        if m.pressure >= PressureLevel::Red {
            let mut err = RvtError::new(
                ErrorCode::MemoryRefused,
                format!(
                    "Memory pressure is {:?} ({}% load, {:.1} GB avail); refusing open.",
                    m.pressure, m.memory_load_pct, m.avail_gb
                ),
            );
            err.retry_after_secs = Some(20);
            return Err(err);
        }
        if launching_new && m.pressure >= PressureLevel::Yellow {
            let mut err = RvtError::new(
                ErrorCode::MemoryRefused,
                format!(
                    "Memory pressure is {:?}; refusing new Revit launch.",
                    m.pressure
                ),
            );
            err.retry_after_secs = Some(15);
            return Err(err);
        }

        let predicted_bytes = self
            .ledger
            .predict_model_memory_bytes(model_key, year, file_size, launching_new)
            .unwrap_or(512 * 1024 * 1024);
        let predicted_gb = predicted_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let reserve_gb = self
            .config
            .memory_thresholds
            .min_reserve_gb
            .max(m.total_ram_gb * self.config.memory_thresholds.min_reserve_pct);

        if m.total_ram_gb > 0.0 && (m.avail_gb - predicted_gb) < reserve_gb {
            let mut err = RvtError::new(
                ErrorCode::MemoryRefused,
                format!(
                    "Admission refused: predicted footprint {:.2} GB would drop available RAM ({:.2} GB) below reserve ({:.2} GB).",
                    predicted_gb, m.avail_gb, reserve_gb
                ),
            );
            err.retry_after_secs = Some(30);
            return Err(err);
        }
        Ok(())
    }

    async fn send_to_instance(
        &self,
        pid: u32,
        command: HostCommand,
        timeout: Duration,
    ) -> Result<rvt_protocol::HostResponse, RvtError> {
        let (pipe_name, token, exec_slot) = {
            let map = self.instances.lock().unwrap();
            let Some(inst) = map.get(&pid) else {
                return Err(RvtError::new(
                    ErrorCode::InstanceLost,
                    format!("Revit instance PID {pid} is no longer tracked."),
                ));
            };
            (
                inst.summary.pipe_name.clone(),
                inst.token.clone(),
                inst.exec_slot.clone(),
            )
        };

        let _slot_guard = exec_slot.lock().await;
        let task_label = describe_host_command(&command);
        {
            let mut map = self.instances.lock().unwrap();
            if let Some(inst) = map.get_mut(&pid) {
                inst.summary.state = InstanceState::Busy;
                inst.summary.current_task = Some(task_label);
                inst.last_used = Utc::now();
            }
        }
        self.sync_overlay();

        let host_req = HostRequest {
            request_id: Uuid::new_v4().simple().to_string(),
            token,
            command,
        };

        let res = send_host_request(&pipe_name, &host_req, timeout).await;

        {
            let mut map = self.instances.lock().unwrap();
            if let Some(inst) = map.get_mut(&pid) {
                inst.summary.current_task = None;
                match &res {
                    Ok(hr) => {
                        if !hr.documents.is_empty() {
                            inst.summary.documents = hr.documents.clone();
                        }
                        inst.summary.state = if inst.summary.documents.is_empty() {
                            InstanceState::Ready
                        } else {
                            InstanceState::Idle
                        };
                        inst.summary.last_heartbeat = Utc::now();
                    }
                    Err(_) => {
                        inst.summary.state = if is_process_alive(pid) {
                            InstanceState::Unresponsive
                        } else {
                            InstanceState::Exited
                        };
                    }
                }
            }
        }
        self.sync_overlay();

        res.map_err(|e| {
            let code = if is_process_alive(pid) {
                ErrorCode::InstanceUnresponsive
            } else {
                ErrorCode::InstanceLost
            };
            RvtError::new(code, format!("Failed communicating with Revit PID {pid}: {e}"))
        })
    }

    async fn notify_instances_session_ended(&self, session_id: &str) {
        let targets: Vec<(String, String)> = self
            .instances
            .lock()
            .unwrap()
            .values()
            .filter(|i| i.summary.state != InstanceState::Exited)
            .map(|i| (i.summary.pipe_name.clone(), i.token.clone()))
            .collect();

        for (pipe_name, token) in targets {
            let _ = send_host_request(
                &pipe_name,
                &HostRequest {
                    request_id: Uuid::new_v4().simple().to_string(),
                    token,
                    command: HostCommand::EndSession {
                        session_id: session_id.to_string(),
                    },
                },
                Duration::from_secs(2),
            )
            .await;
        }
    }

    fn instance_ref(&self, pid: u32) -> Option<InstanceRef> {
        self.instances
            .lock()
            .unwrap()
            .get(&pid)
            .map(|i| InstanceRef {
                pid: i.summary.pid,
                year: i.summary.year,
                managed: i.summary.managed,
            })
    }

    fn ok_json(&self, value: serde_json::Value) -> BrokerResponse {
        BrokerResponse {
            ok: true,
            run_id: None,
            instance: None,
            doc: None,
            lease: None,
            changes: None,
            sync_included: None,
            result: Some(value),
            error: None,
            machine: self.machine_snapshot(),
        }
    }

    fn error_response(&self, err: RvtError) -> BrokerResponse {
        BrokerResponse {
            ok: false,
            run_id: None,
            instance: None,
            doc: None,
            lease: None,
            changes: None,
            sync_included: None,
            result: None,
            error: Some(err),
            machine: self.machine_snapshot(),
        }
    }
}

fn describe_host_command(cmd: &HostCommand) -> String {
    match cmd {
        HostCommand::Ping | HostCommand::Status => "Checking Revit status".to_string(),
        HostCommand::OpenDocument { path, .. } => {
            let name = Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("model");
            format!("Opening {name}")
        }
        HostCommand::ExecuteScript { title, .. } => format!("Running: {title}"),
        HostCommand::QueryElements { category, .. } => format!("Querying {category}"),
        HostCommand::ExportViewImage { view_ref, .. } => match view_ref.as_deref() {
            Some(v) if !v.is_empty() => format!("Screenshot: {v}"),
            _ => "Exporting view screenshot".to_string(),
        },
        HostCommand::SaveDocument { .. } => "Saving model".to_string(),
        HostCommand::SyncDocument { .. } => "Syncing with central".to_string(),
        HostCommand::CloseDocument { .. } => "Closing model".to_string(),
        HostCommand::EndSession { .. } => "Cleaning up session".to_string(),
        HostCommand::Shutdown => "Stopping Revit".to_string(),
    }
}

fn resolve_central_identity(cid: &CentralIdentity) -> CentralIdentity {
    match cid {
        CentralIdentity::File { unc_path } => CentralIdentity::File {
            unc_path: normalize_file_path(&resolve_unc_path(unc_path)),
        },
        other => other.clone(),
    }
}

fn generate_token() -> String {
    let mut buf = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

pub fn make_caller_context(session_id: Option<String>, agent_label: Option<String>) -> CallerContext {
    let pid = std::process::id();
    let (parent_pid, process_chain) = rvt_win32::process_chain(pid);
    let (windows_user, machine_name) = rvt_win32::current_user_and_machine();
    let label = agent_label
        .or_else(|| std::env::var("RVT_AGENT").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "agent".to_string());
    let sid = session_id
        .or_else(|| std::env::var("RVT_SESSION").ok())
        .filter(|s| !s.is_empty());

    CallerContext {
        session_id: sid,
        agent_label: label,
        caller_pid: pid,
        parent_pid,
        process_chain,
        windows_user,
        machine_name,
    }
}

pub async fn ping_broker(pipe_name: &str) -> Result<bool> {
    let req = BrokerRequest {
        request_id: Uuid::new_v4().simple().to_string(),
        caller: make_caller_context(None, Some("ping".into())),
        command: BrokerCommand::Ping,
    };
    let resp = pipe::send_broker_request(pipe_name, &req, Duration::from_secs(2)).await?;
    if resp.ok {
        Ok(true)
    } else {
        Err(anyhow!("broker ping failed"))
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use rvt_protocol::{ElementChange, HostResponse, ParameterDelta};
    use tempfile::TempDir;

    #[tokio::test]
    async fn experimental_revit_registers_flagged_and_on_net_framework() {
        let tmp = TempDir::new().unwrap();
        let mut cfg = BrokerConfig::default();
        cfg.rvt_home = tmp.path().to_path_buf();
        cfg.enable_background_monitors = false;
        let broker = Broker::new(cfg).unwrap();

        for (pid, year, experimental) in [(4_000_000_001, 2022, true), (4_000_000_002, 2024, false)] {
            let resp = broker
                .handle_request(BrokerRequest {
                    request_id: "reg".into(),
                    caller: make_caller_context(None, Some("test".into())),
                    command: BrokerCommand::HostRegister {
                        instance_id: format!("inst_{year}"),
                        pid,
                        year,
                        build: None,
                        managed: false,
                        pipe_name: rvt_protocol::host_pipe_name(pid),
                        token: "fixture-host-token".into(),
                        documents: vec![],
                    },
                })
                .await;
            assert!(resp.ok, "Revit {year}");
            assert_eq!(resp.result.unwrap()["experimental"], experimental, "Revit {year}");
            assert_eq!(broker.instances.lock().unwrap()[&pid].target_tfm, "net48", "Revit {year}");
        }
    }

    #[tokio::test]
    async fn full_broker_pipe_rvtc_ledger_and_central_claim_e2e() {
        let tmp = TempDir::new().unwrap();
        let uniq = Uuid::new_v4().simple().to_string();
        let broker_pipe = format!(r"\\.\pipe\rvt-test-broker-{uniq}");
        let host_pipe = format!(r"\\.\pipe\rvt-test-host-{uniq}");
        let host_token = "fixture-host-token".to_string();
        let mock_pid = std::process::id();

        let mut cfg = BrokerConfig::default();
        cfg.rvt_home = tmp.path().to_path_buf();
        cfg.broker_pipe = broker_pipe.clone();
        cfg.enable_background_monitors = false;

        let broker = Broker::new(cfg).unwrap();
        let shutdown = broker.shutdown_handle();
        let broker_task = tokio::spawn({
            let b = broker.clone();
            async move { b.run_server().await }
        });

        let mock_host_pipe = host_pipe.clone();
        let mock_host_token = host_token.clone();
        let host_task = tokio::spawn(async move {
            let mut srv = create_secure_pipe_server(&mock_host_pipe, true).unwrap();
            for _ in 0..4 {
                srv.connect().await.unwrap();
                let conn = srv;
                srv = create_secure_pipe_server(&mock_host_pipe, false).unwrap();
                let tok = mock_host_token.clone();
                let (rh, mut wh) = tokio::io::split(conn);
                let mut reader = BufReader::new(rh);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() > 0 {
                    let hreq: HostRequest = serde_json::from_str(&line).unwrap();
                    assert_eq!(hreq.token, tok);
                    let resp = match hreq.command {
                        HostCommand::ExecuteScript {
                            assembly_bytes_b64, ..
                        } => {
                            let bytes = base64::Engine::decode(
                                &base64::engine::general_purpose::STANDARD,
                                &assembly_bytes_b64,
                            )
                            .unwrap();
                            assert_eq!(&bytes[0..2], b"MZ");
                            HostResponse {
                                request_id: hreq.request_id,
                                ok: true,
                                result: Some(serde_json::json!({ "walls_updated": 3 })),
                                error_code: None,
                                error_message: None,
                                doc_version_before: Some("v1".into()),
                                doc_version_after: Some("v2".into()),
                                transactions: vec![TransactionChange {
                                    name: "Update Wall Marks".into(),
                                    added: vec![],
                                    modified: vec![ElementChange {
                                        unique_id: "uid-wall-777".into(),
                                        element_id: 9001,
                                        category: Some("Walls".into()),
                                        action: "modified".into(),
                                        parameters: vec![ParameterDelta {
                                            name: "Mark".into(),
                                            before: Some("W1".into()),
                                            after: Some("W1-CLEAN".into()),
                                        }],
                                    }],
                                    deleted: vec![],
                                }],
                                pinned: false,
                                pin_reason: None,
                                leaked_bytes: 0,
                                documents: vec![],
                                duration_ms: 42,
                            }
                        }
                        HostCommand::SyncDocument { comment, .. } => HostResponse {
                            request_id: hreq.request_id,
                            ok: true,
                            result: Some(serde_json::json!({ "synced": true, "comment": comment })),
                            error_code: None,
                            error_message: None,
                            doc_version_before: Some("v2".into()),
                            doc_version_after: Some("v3".into()),
                            transactions: vec![],
                            pinned: false,
                            pin_reason: None,
                            leaked_bytes: 0,
                            documents: vec![],
                            duration_ms: 88,
                        },
                        _ => HostResponse {
                            request_id: hreq.request_id,
                            ok: true,
                            result: Some(serde_json::json!({ "ok": true })),
                            error_code: None,
                            error_message: None,
                            doc_version_before: None,
                            doc_version_after: None,
                            transactions: vec![],
                            pinned: false,
                            pin_reason: None,
                            leaked_bytes: 0,
                            documents: vec![],
                            duration_ms: 5,
                        },
                    };
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    wh.write_all(out.as_bytes()).await.unwrap();
                    wh.flush().await.unwrap();
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(80)).await;

        let doc_summary = DocumentSummary {
            id: "d_tower".into(),
            title: "Tower".into(),
            path: Some(r"C:\Local\Tower_alice.rvt".into()),
            normalized_path: Some(r"C:\Local\Tower_alice.rvt".into()),
            central: Some(r"\\srv\projects\Tower_Central.rvt".into()),
            central_identity: Some(CentralIdentity::File {
                unc_path: r"\\srv\projects\Tower_Central.rvt".into(),
            }),
            is_workshared: true,
            is_detached: false,
            is_readonly: false,
            is_background: true,
            is_modified: false,
            version_guid: Some("v1".into()),
            pending_agent_runs: 0,
            pending_human_transactions: 0,
        };

        let send = |cmd: BrokerCommand, sid: Option<String>| {
            let bp = broker_pipe.clone();
            async move {
                pipe::send_broker_request(
                    &bp,
                    &BrokerRequest {
                        request_id: Uuid::new_v4().simple().to_string(),
                        caller: make_caller_context(sid, Some("claude-test".into())),
                        command: cmd,
                    },
                    Duration::from_secs(15),
                )
                .await
                .unwrap()
            }
        };

        let reg = send(
            BrokerCommand::HostRegister {
                instance_id: "inst_mock_2024".into(),
                pid: mock_pid,
                year: 2024,
                build: Some("24.3.60.12".into()),
                managed: true,
                pipe_name: host_pipe.clone(),
                token: host_token.clone(),
                documents: vec![doc_summary],
            },
            None,
        )
        .await;
        assert!(reg.ok);

        let sess_resp = send(
            BrokerCommand::SessionStart {
                name: "wall-cleanup".into(),
                ttl_secs: 300,
            },
            None,
        )
        .await;
        assert!(sess_resp.ok);
        let sid = sess_resp.result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_string();

        let central_chk = send(
            BrokerCommand::HostCheckCentralOpen {
                pid: mock_pid + 999,
                token: "other".into(),
                central: CentralIdentity::File {
                    unc_path: r"\\srv\projects\Tower_Central.rvt".into(),
                },
                is_detached: false,
            },
            None,
        )
        .await;
        assert!(!central_chk.ok);
        assert_eq!(central_chk.error.unwrap().code, ErrorCode::CentralInUse);

        let run_resp = send(
            BrokerCommand::Run {
                doc: "d_tower".into(),
                source: r#"ctx.Output["ok"] = true;"#.into(),
                snippet_mode: true,
                title: Some("Clean Wall Marks".into()),
                args: None,
                timeout_secs: 30,
                dry_run: false,
                read_only: false,
                no_tx_group: false,
                wait_secs: 10,
            },
            Some(sid.clone()),
        )
        .await;
        assert!(run_resp.ok, "Run failed: {:?}", run_resp.error);
        let run_id = run_resp.run_id.clone().unwrap();
        assert_eq!(run_resp.changes.unwrap().modified, 1);

        let hum = send(
            BrokerCommand::HostReportExternalTx {
                pid: mock_pid,
                token: host_token.clone(),
                doc_id: "d_tower".into(),
                doc_path: Some(r"C:\Local\Tower_alice.rvt".into()),
                central_identity: Some(r"\\srv\projects\Tower_Central.rvt".into()),
                actor_kind: "human".into(),
                windows_user: "alice".into(),
                transactions: vec![TransactionChange {
                    name: "Move Wall".into(),
                    added: vec![],
                    modified: vec![ElementChange {
                        unique_id: "uid-wall-777".into(),
                        element_id: 9001,
                        category: Some("Walls".into()),
                        action: "modified".into(),
                        parameters: vec![],
                    }],
                    deleted: vec![],
                }],
                doc_version_after: Some("v2b".into()),
            },
            None,
        )
        .await;
        assert!(hum.ok);

        let sync_resp = send(
            BrokerCommand::Sync {
                doc: "d_tower".into(),
                comment: Some("End of wall cleanup".into()),
                compact: false,
                wait_secs: 10,
            },
            Some(sid.clone()),
        )
        .await;
        assert!(sync_resp.ok, "Sync failed: {:?}", sync_resp.error);
        let inc = sync_resp.sync_included.unwrap();
        assert_eq!(inc.agent_runs, 1);
        assert_eq!(inc.human_transactions, 1);
        let sync_id = sync_resp.run_id.unwrap();

        let blame_resp = send(
            BrokerCommand::Blame {
                element_ref: "uid-wall-777".into(),
                doc: Some("Tower".into()),
            },
            Some(sid.clone()),
        )
        .await;
        assert!(blame_resp.ok);
        let blame_arr = blame_resp.result.unwrap();
        let items = blame_arr.as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["entry_id"].as_str(), Some(run_id.as_str()));
        assert_eq!(items[0]["synced_by_entry_id"].as_str(), Some(sync_id.as_str()));
        assert_eq!(items[1]["agent_label"].as_str(), Some("human:alice"));

        let ver_resp = send(BrokerCommand::LedgerVerify, None).await;
        assert!(ver_resp.ok);
        assert_eq!(ver_resp.result.unwrap()["ok"].as_bool(), Some(true));

        let _ = send(BrokerCommand::SessionEnd { session_id: sid }, None).await;
        shutdown.notify_waiters();
        let _ = broker_task.await;
        host_task.abort();
    }
}
