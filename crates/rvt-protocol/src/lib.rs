use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SUPPORTED_YEARS: [u16; 8] = [2020, 2021, 2022, 2023, 2024, 2025, 2026, 2027];

pub const EXPERIMENTAL_YEARS: [u16; 4] = [2020, 2021, 2022, 2023];

pub const LAST_NET_FRAMEWORK_YEAR: u16 = 2024;

pub fn is_experimental_year(year: u16) -> bool {
    EXPERIMENTAL_YEARS.contains(&year)
}

pub fn uses_net_framework(year: u16) -> bool {
    year <= LAST_NET_FRAMEWORK_YEAR
}

pub fn default_tfm_for_year(year: u16) -> &'static str {
    if uses_net_framework(year) {
        "net48"
    } else if year >= 2027 {
        "net10.0"
    } else {
        "net8.0"
    }
}

pub const DEFAULT_BROKER_PIPE: &str = r"\\.\pipe\rvt-broker-v1";

pub fn host_pipe_name(pid: u32) -> String {
    format!(r"\\.\pipe\rvt-host-{pid}")
}

pub fn addin_id_for_year(year: u16) -> Option<&'static str> {
    match year {
        2020 => Some("8c4b9e10-2020-4f1a-9b3c-7d2e8a1f0020"),
        2021 => Some("8c4b9e10-2021-4f1a-9b3c-7d2e8a1f0021"),
        2022 => Some("8c4b9e10-2022-4f1a-9b3c-7d2e8a1f0022"),
        2023 => Some("8c4b9e10-2023-4f1a-9b3c-7d2e8a1f0023"),
        2024 => Some("8c4b9e10-2024-4f1a-9b3c-7d2e8a1f0024"),
        2025 => Some("8c4b9e10-2025-4f1a-9b3c-7d2e8a1f0025"),
        2026 => Some("8c4b9e10-2026-4f1a-9b3c-7d2e8a1f0026"),
        2027 => Some("8c4b9e10-2027-4f1a-9b3c-7d2e8a1f0027"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    LeaseTimeout,
    DocLocked,
    CentralInUse,
    BlockedByDialog,
    MemoryRefused,
    VersionMismatch,
    InstanceUnresponsive,
    InstanceLost,
    CompileError,
    ScriptError,
    SessionNotFound,
    DocumentNotFound,
    InstanceNotFound,
    BrokerUnavailable,
    InvalidRequest,
    InternalError,
}

impl ErrorCode {
    pub fn exit_code(self) -> i32 {
        match self {
            ErrorCode::LeaseTimeout => 10,
            ErrorCode::DocLocked => 11,
            ErrorCode::CentralInUse => 12,
            ErrorCode::BlockedByDialog => 13,
            ErrorCode::MemoryRefused => 14,
            ErrorCode::VersionMismatch => 15,
            ErrorCode::InstanceUnresponsive => 16,
            ErrorCode::InstanceLost => 17,
            ErrorCode::CompileError => 20,
            ErrorCode::ScriptError => 21,
            ErrorCode::SessionNotFound => 22,
            ErrorCode::DocumentNotFound => 23,
            ErrorCode::InstanceNotFound => 24,
            ErrorCode::BrokerUnavailable => 25,
            ErrorCode::InvalidRequest => 2,
            ErrorCode::InternalError => 1,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RvtError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holder: Option<LeaseHolderInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<CompileDiagnostic>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl RvtError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_secs: None,
            holder: None,
            dialog_title: None,
            diagnostics: None,
            details: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Launching,
    Ready,
    Idle,
    Busy,
    Blocked,
    Unresponsive,
    Quarantined,
    Exited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    Green,
    Yellow,
    Red,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    Read,
    Write,
    Lifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorksharingMode {
    NotEnabled,
    Local,
    Central,
    Cloud,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RvtFileInfo {
    pub path: String,
    pub file_size_bytes: u64,
    pub saved_in_year: Option<u16>,
    pub build: Option<String>,
    pub worksharing: WorksharingMode,
    pub central_path: Option<String>,
    pub normalized_central: Option<String>,
    pub cloud_project_guid: Option<String>,
    pub cloud_model_guid: Option<String>,
    pub username: Option<String>,
    pub last_save_path: Option<String>,
    pub locale: Option<String>,
    pub all_local_changes_saved: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CentralIdentity {
    File { unc_path: String },
    Cloud { project_guid: String, model_guid: String },
}

impl CentralIdentity {
    pub fn key(&self) -> String {
        match self {
            CentralIdentity::File { unc_path } => format!("file:{}", unc_path.to_lowercase()),
            CentralIdentity::Cloud {
                project_guid,
                model_guid,
            } => format!(
                "cloud:{}:{}",
                project_guid.to_lowercase(),
                model_guid.to_lowercase()
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RevitInstall {
    pub year: u16,
    #[serde(default)]
    pub experimental: bool,
    pub install_dir: String,
    pub revit_exe: String,
    pub revit_api_dll: String,
    pub revit_api_version: Option<String>,
    pub target_tfm: String,
    pub addin_id: String,
    pub addin_manifest_installed: bool,
    pub addin_approved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineSnapshot {
    pub pressure: PressureLevel,
    pub memory_load_pct: u32,
    pub total_ram_gb: f64,
    pub avail_gb: f64,
    pub commit_used_gb: f64,
    pub commit_limit_gb: f64,
    pub commit_load_pct: u32,
    pub temp_disk_free_gb: f64,
    pub warnings: Vec<String>,
    pub sampled_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstanceMetrics {
    pub private_bytes: u64,
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub gdi_handles: u32,
    pub user_handles: u32,
    pub leaked_bytes: u64,
    pub pinned_runs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentSummary {
    pub id: String,
    pub title: String,
    pub path: Option<String>,
    pub normalized_path: Option<String>,
    pub central: Option<String>,
    pub central_identity: Option<CentralIdentity>,
    pub is_workshared: bool,
    pub is_detached: bool,
    pub is_readonly: bool,
    pub is_background: bool,
    pub is_modified: bool,
    pub version_guid: Option<String>,
    pub pending_agent_runs: u32,
    pub pending_human_transactions: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PillPosition {
    Top,
    RightMiddle,
    LeftMiddle,
    Tray,
    Off,
}

impl Default for PillPosition {
    fn default() -> Self {
        Self::Tray
    }
}

impl PillPosition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::RightMiddle => "right-middle",
            Self::LeftMiddle => "left-middle",
            Self::Tray => "tray",
            Self::Off => "off",
        }
    }

    pub fn next_visible(self) -> Self {
        match self {
            Self::Tray => Self::Top,
            Self::Top => Self::RightMiddle,
            Self::RightMiddle => Self::LeftMiddle,
            Self::LeftMiddle => Self::Tray,
            Self::Off => Self::Tray,
        }
    }
}

impl std::fmt::Display for PillPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for PillPosition {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "top" | "top-center" => Ok(Self::Top),
            "right-middle" | "right" | "middle-right" => Ok(Self::RightMiddle),
            "left-middle" | "left" | "middle-left" => Ok(Self::LeftMiddle),
            "tray" | "bottom-right" => Ok(Self::Tray),
            "off" | "none" | "hidden" => Ok(Self::Off),
            other => Err(format!(
                "Invalid pill position '{other}'. Valid values: top, right-middle, left-middle, tray, off."
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceSummary {
    pub instance_id: String,
    pub pid: u32,
    pub year: u16,
    #[serde(default)]
    pub experimental: bool,
    pub build: Option<String>,
    pub managed: bool,
    pub state: InstanceState,
    pub pipe_name: String,
    pub started_at: DateTime<Utc>,
    pub last_heartbeat: DateTime<Utc>,
    pub current_run_id: Option<String>,
    pub current_holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
    pub blocking_dialog: Option<String>,
    pub recycle_pending: bool,
    pub documents: Vec<DocumentSummary>,
    pub metrics: InstanceMetrics,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub name: String,
    pub agent_label: String,
    pub parent_pid: Option<u32>,
    pub process_chain: Vec<String>,
    pub ttl_secs: u64,
    pub created_at: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseHolderInfo {
    pub lease_id: String,
    pub session_id: String,
    pub agent_label: String,
    pub mode: LeaseMode,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub lease_id: String,
    pub doc_key: String,
    pub instance_pid: Option<u32>,
    pub session_id: String,
    pub agent_label: String,
    pub mode: LeaseMode,
    pub explicit: bool,
    pub ttl_secs: u64,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseSummary {
    pub id: String,
    pub mode: LeaseMode,
    pub waited_ms: u64,
    pub held_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileDiagnostic {
    pub id: String,
    pub severity: String,
    pub message: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileRequest {
    pub request_id: String,
    pub source: String,
    pub revit_year: u16,
    pub target_tfm: String,
    pub revit_dir: Option<String>,
    pub runtime_dll_path: String,
    pub snippet_mode: bool,
    pub run_and_collect_checks: bool,
    #[serde(default)]
    pub session_assembly_bytes_b64: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileResponse {
    pub request_id: String,
    pub ok: bool,
    pub assembly_bytes_b64: Option<String>,
    pub content_hash: Option<String>,
    pub entry_type: Option<String>,
    pub requires_fallback_load: bool,
    pub fallback_reasons: Vec<String>,
    pub diagnostics: Vec<CompileDiagnostic>,
    pub compile_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterDelta {
    pub name: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementChange {
    pub unique_id: String,
    pub element_id: i64,
    pub category: Option<String>,
    pub action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<ParameterDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionChange {
    pub name: String,
    pub added: Vec<ElementChange>,
    pub modified: Vec<ElementChange>,
    pub deleted: Vec<ElementChange>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChangeCounts {
    pub added: usize,
    pub modified: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncIncluded {
    pub agent_runs: u32,
    pub human_transactions: u32,
    pub run_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub seq: i64,
    pub entry_id: String,
    pub kind: String,
    pub timestamp: DateTime<Utc>,
    pub session_id: Option<String>,
    pub agent_label: String,
    pub process_chain: Vec<String>,
    pub windows_user: String,
    pub machine_name: String,
    pub instance_pid: u32,
    pub revit_year: u16,
    pub revit_build: Option<String>,
    pub doc_id: Option<String>,
    pub doc_path: Option<String>,
    pub central_identity: Option<String>,
    pub doc_version_before: Option<String>,
    pub doc_version_after: Option<String>,
    pub script_hash: Option<String>,
    pub title: Option<String>,
    pub args_json: Option<serde_json::Value>,
    pub ok: bool,
    pub result_json: Option<serde_json::Value>,
    pub error_json: Option<serde_json::Value>,
    pub lease_id: Option<String>,
    pub lease_mode: Option<LeaseMode>,
    pub queued_ms: u64,
    pub duration_ms: u64,
    pub pinned: bool,
    pub pin_reason: Option<String>,
    pub leaked_bytes: u64,
    pub transactions: Vec<TransactionChange>,
    pub sync_included: Option<SyncIncluded>,
    pub synced_by_entry_id: Option<String>,
    pub prev_hash: String,
    pub entry_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogObservation {
    pub pid: u32,
    pub process_name: String,
    pub hwnd: usize,
    pub title: String,
    pub class_name: String,
    pub is_licensing: bool,
    pub matched_rule: Option<String>,
    pub action_taken: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogRule {
    pub name: String,
    pub title_contains: String,
    pub action: String,
    pub button_text: Option<String>,
    #[serde(default)]
    pub managed_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokerRequest {
    pub request_id: String,
    pub caller: CallerContext,
    pub command: BrokerCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallerContext {
    pub session_id: Option<String>,
    pub agent_label: String,
    pub caller_pid: u32,
    pub parent_pid: Option<u32>,
    pub process_chain: Vec<String>,
    pub windows_user: String,
    pub machine_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BrokerCommand {
    Ping,
    Shutdown,
    Status,
    SessionStart {
        name: String,
        ttl_secs: u64,
    },
    SessionEnd {
        session_id: String,
    },
    SessionList,
    InstanceList,
    InstanceLaunch {
        year: u16,
        hidden: bool,
        language: Option<String>,
        force: bool,
        #[serde(default)]
        wait_ready_secs: Option<u64>,
    },
    InstanceRecycle {
        target: String,
    },
    InstanceStop {
        target: String,
        force: bool,
    },
    HostRegister {
        instance_id: String,
        pid: u32,
        year: u16,
        build: Option<String>,
        managed: bool,
        pipe_name: String,
        token: String,
        documents: Vec<DocumentSummary>,
    },
    HostHeartbeat {
        pid: u32,
        token: String,
        state: InstanceState,
        blocking_dialog: Option<String>,
        documents: Vec<DocumentSummary>,
        leaked_bytes: u64,
        pinned_runs: u32,
    },
    HostCheckCentralOpen {
        pid: u32,
        token: String,
        central: CentralIdentity,
        is_detached: bool,
    },
    HostReportExternalTx {
        pid: u32,
        token: String,
        doc_id: String,
        doc_path: Option<String>,
        central_identity: Option<String>,
        actor_kind: String,
        windows_user: String,
        transactions: Vec<TransactionChange>,
        doc_version_after: Option<String>,
    },
    Open {
        model_path: String,
        ui: bool,
        detach: bool,
        readonly: bool,
        allow_upgrade: bool,
        year: Option<u16>,
        wait_secs: u64,
    },
    Run {
        doc: String,
        source: String,
        snippet_mode: bool,
        title: Option<String>,
        args: Option<serde_json::Value>,
        timeout_secs: u64,
        dry_run: bool,
        read_only: bool,
        #[serde(default)]
        no_tx_group: bool,
        wait_secs: u64,
    },
    Query {
        doc: String,
        category: String,
        params: Vec<String>,
        limit: Option<usize>,
        wait_secs: u64,
    },
    Screenshot {
        doc: String,
        view: Option<String>,
        out_path: Option<String>,
        width: u32,
        isolate_ids: Vec<String>,
        section_box: bool,
        wait_secs: u64,
    },
    Overlay {
        position: Option<PillPosition>,
        preview_secs: Option<u64>,
    },
    Save {
        doc: String,
        #[serde(default)]
        preview_view: Option<String>,
        wait_secs: u64,
    },
    Sync {
        doc: String,
        comment: Option<String>,
        compact: bool,
        wait_secs: u64,
    },
    Close {
        doc: String,
        save: bool,
        wait_secs: u64,
    },
    LeaseAcquire {
        doc: String,
        mode: LeaseMode,
        wait_secs: u64,
        ttl_secs: u64,
    },
    LeaseRenew {
        lease_id: String,
        ttl_secs: u64,
    },
    LeaseRelease {
        lease_id: String,
    },
    LeaseList,
    Blame {
        element_ref: String,
        doc: Option<String>,
    },
    Log {
        doc: Option<String>,
        agent: Option<String>,
        since: Option<DateTime<Utc>>,
        limit: usize,
        #[serde(default)]
        verbose: bool,
    },
    Show {
        run_id: String,
    },
    Diff {
        run_id: String,
    },
    LedgerVerify,
    LedgerExport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokerResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<InstanceRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<DocRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changes: Option<ChangeCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_included: Option<SyncIncluded>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RvtError>,
    pub machine: MachineSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceRef {
    pub pid: u32,
    pub year: u16,
    pub managed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocRef {
    pub id: String,
    pub path: Option<String>,
    pub central: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostRequest {
    pub request_id: String,
    pub token: String,
    pub command: HostCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HostCommand {
    Ping,
    Status,
    OpenDocument {
        path: String,
        ui: bool,
        detach: bool,
        readonly: bool,
    },
    ExecuteScript {
        run_id: String,
        session_id: String,
        agent_label: String,
        title: String,
        doc_id: String,
        content_hash: String,
        assembly_bytes_b64: String,
        entry_type: String,
        requires_fallback_load: bool,
        args_json: Option<serde_json::Value>,
        dry_run: bool,
        #[serde(default)]
        read_only: bool,
        #[serde(default)]
        no_tx_group: bool,
        lease_id: Option<String>,
        lease_mode: Option<LeaseMode>,
    },
    QueryElements {
        doc_id: String,
        category: String,
        params: Vec<String>,
        limit: Option<usize>,
    },
    ExportViewImage {
        doc_id: String,
        view_ref: Option<String>,
        out_path: String,
        pixel_size: u32,
        isolate_ids: Vec<String>,
        section_box: bool,
    },
    SaveDocument {
        doc_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_view: Option<String>,
    },
    SyncDocument {
        doc_id: String,
        comment: Option<String>,
        compact: bool,
    },
    CloseDocument {
        doc_id: String,
        save: bool,
    },
    EndSession {
        session_id: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostResponse {
    pub request_id: String,
    pub ok: bool,
    pub result: Option<serde_json::Value>,
    pub error_code: Option<ErrorCode>,
    pub error_message: Option<String>,
    pub doc_version_before: Option<String>,
    pub doc_version_after: Option<String>,
    #[serde(default)]
    pub transactions: Vec<TransactionChange>,
    #[serde(default)]
    pub pinned: bool,
    pub pin_reason: Option<String>,
    #[serde(default)]
    pub leaked_bytes: u64,
    #[serde(default)]
    pub documents: Vec<DocumentSummary>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusPayload {
    pub broker_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_desktop: Option<String>,
    pub started_at: DateTime<Utc>,
    pub instances: Vec<InstanceSummary>,
    pub sessions: Vec<SessionInfo>,
    pub leases: Vec<LeaseInfo>,
    pub central_claims: BTreeMap<String, CentralClaimSummary>,
    pub dialogs: Vec<DialogObservation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CentralClaimSummary {
    pub central_key: String,
    pub instance_pid: u32,
    pub revit_year: u16,
    pub session_name: Option<String>,
    pub doc_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_supported_year_has_its_own_addin_id() {
        let ids: HashSet<&str> = SUPPORTED_YEARS
            .iter()
            .map(|y| addin_id_for_year(*y).unwrap_or_else(|| panic!("no AddInId for {y}")))
            .collect();
        assert_eq!(ids.len(), SUPPORTED_YEARS.len());
    }

    #[test]
    fn published_addin_ids_never_change() {
        for (year, id) in [
            (2024, "8c4b9e10-2024-4f1a-9b3c-7d2e8a1f0024"),
            (2025, "8c4b9e10-2025-4f1a-9b3c-7d2e8a1f0025"),
            (2026, "8c4b9e10-2026-4f1a-9b3c-7d2e8a1f0026"),
            (2027, "8c4b9e10-2027-4f1a-9b3c-7d2e8a1f0027"),
        ] {
            assert_eq!(addin_id_for_year(year), Some(id));
        }
    }

    #[test]
    fn experimental_years_are_supported_and_exclude_released_ones() {
        assert!(EXPERIMENTAL_YEARS.iter().all(|y| SUPPORTED_YEARS.contains(y)));
        for year in 2024..=2027 {
            assert!(!is_experimental_year(year), "Revit {year}");
        }
        assert!(!is_experimental_year(2019), "unsupported is not experimental");
    }

    #[test]
    fn default_tfm_follows_revits_runtime() {
        for year in 2020..=2024 {
            assert_eq!(default_tfm_for_year(year), "net48", "Revit {year}");
        }
        assert_eq!(default_tfm_for_year(2025), "net8.0");
        assert_eq!(default_tfm_for_year(2026), "net8.0");
        assert_eq!(default_tfm_for_year(2027), "net10.0");
    }
}
