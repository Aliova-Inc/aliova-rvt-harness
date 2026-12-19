use rvt_protocol::{DialogRule, PillPosition, DEFAULT_BROKER_PIPE};
use rvt_win32::MemoryThresholds;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserSettings {
    #[serde(default)]
    pub pill_position: PillPosition,
}

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub rvt_home: PathBuf,
    pub broker_pipe: String,
    pub rvtc_path: Option<PathBuf>,
    pub runtime_dll_override: Option<PathBuf>,
    pub addins_root_override: Option<PathBuf>,
    pub memory_thresholds: MemoryThresholds,
    pub dialog_rules: Vec<DialogRule>,
    pub unresponsive_timeout_secs: u64,
    pub instance_memory_ceiling_bytes: u64,
    pub instance_leak_budget_bytes: u64,
    pub max_instance_age_secs: u64,
    pub enable_background_monitors: bool,
    pub enable_overlay: bool,
    pub pill_position: PillPosition,
}

impl Default for BrokerConfig {
    fn default() -> Self {
        let rvt_home = std::env::var_os("RVT_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|p| PathBuf::from(p).join("rvt"))
                    .unwrap_or_else(|| PathBuf::from(".rvt"))
            });

        let broker_pipe = std::env::var("RVT_BROKER_PIPE")
            .unwrap_or_else(|_| DEFAULT_BROKER_PIPE.to_string());

        let rvtc_path = std::env::var_os("RVT_COMPILER_PATH")
            .map(PathBuf::from)
            .or_else(|| discover_rvtc_path(&rvt_home));

        let dialog_rules = load_dialog_rules(&rvt_home);
        let pill_position = std::env::var("RVT_PILL_POSITION")
            .ok()
            .and_then(|s| s.parse::<PillPosition>().ok())
            .unwrap_or_else(|| load_pill_position(&rvt_home));
        let enable_overlay = std::env::var("RVT_NO_OVERLAY").is_err();

        Self {
            rvt_home,
            broker_pipe,
            rvtc_path,
            runtime_dll_override: None,
            addins_root_override: std::env::var_os("RVT_ADDINS_ROOT").map(PathBuf::from),
            memory_thresholds: MemoryThresholds::default(),
            dialog_rules,
            unresponsive_timeout_secs: 30,
            instance_memory_ceiling_bytes: 12 * 1024 * 1024 * 1024,
            instance_leak_budget_bytes: 128 * 1024 * 1024,
            max_instance_age_secs: 12 * 3600,
            enable_background_monitors: true,
            enable_overlay,
            pill_position,
        }
    }
}

impl BrokerConfig {
    pub fn ledger_db_path(&self) -> PathBuf {
        self.rvt_home.join("ledger.db")
    }

    pub fn addin_dir(&self, year: u16) -> PathBuf {
        self.rvt_home.join("addin").join(year.to_string())
    }

    pub fn runtime_dll_for_year(&self, year: u16, tfm: &str) -> Option<PathBuf> {
        if let Some(ref ov) = self.runtime_dll_override {
            if ov.exists() {
                return Some(ov.clone());
            }
        }
        let installed = self.addin_dir(year).join("RvtRuntime.dll");
        if installed.exists() {
            return Some(installed);
        }
        let mut candidates = vec![
            PathBuf::from(format!(
                r"dotnet\src\RvtHost\bin\Release\revit{year}\RvtRuntime.dll"
            )),
            PathBuf::from(format!(
                r"dotnet\src\RvtRuntime\bin\Release\{tfm}\RvtRuntime.dll"
            )),
            PathBuf::from(format!(
                r"..\..\dotnet\src\RvtHost\bin\Release\revit{year}\RvtRuntime.dll"
            )),
            PathBuf::from(format!(
                r"..\..\dotnet\src\RvtRuntime\bin\Release\{tfm}\RvtRuntime.dll"
            )),
        ];
        if let Some(root) = workspace_root_from_manifest() {
            candidates.push(root.join(format!(
                r"dotnet\src\RvtHost\bin\Release\revit{year}\RvtRuntime.dll"
            )));
            candidates.push(root.join(format!(
                r"dotnet\src\RvtRuntime\bin\Release\{tfm}\RvtRuntime.dll"
            )));
        }
        for c in candidates {
            if c.exists() {
                return Some(c);
            }
        }
        None
    }
}

#[cfg(any(debug_assertions, test))]
fn workspace_root_from_manifest() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
}

#[cfg(not(any(debug_assertions, test)))]
fn workspace_root_from_manifest() -> Option<PathBuf> {
    None
}

pub fn discover_rvtc_path(rvt_home: &Path) -> Option<PathBuf> {
    let installed = rvt_home.join("compiler").join("rvtc.exe");
    if installed.exists() {
        return Some(installed);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join("rvtc.exe");
            if sibling.exists() {
                return Some(sibling);
            }
        }
    }
    let mut dev_paths = vec![
        PathBuf::from(r"dotnet\src\RvtCompiler\bin\Release\net48\rvtc.exe"),
        PathBuf::from(r"..\..\dotnet\src\RvtCompiler\bin\Release\net48\rvtc.exe"),
    ];
    if let Some(root) = workspace_root_from_manifest() {
        dev_paths.push(root.join(r"dotnet\src\RvtCompiler\bin\Release\net48\rvtc.exe"));
    }
    for p in dev_paths {
        if p.exists() {
            return Some(p);
        }
    }
    None
}

pub fn default_dialog_rules() -> Vec<DialogRule> {
    vec![
        DialogRule {
            name: "deny_unapproved_addin_managed".to_string(),
            title_contains: "Security - Unsigned Add-In".to_string(),
            action: "deny_addin".to_string(),
            button_text: Some("Do Not Load".to_string()),
            managed_only: true,
        },
        DialogRule {
            name: "unresolved_references_ignore".to_string(),
            title_contains: "Unresolved References".to_string(),
            action: "click".to_string(),
            button_text: Some("Ignore".to_string()),
            managed_only: true,
        },
        DialogRule {
            name: "autodesk_licensing_report".to_string(),
            title_contains: "Sign in".to_string(),
            action: "report".to_string(),
            button_text: None,
            managed_only: false,
        },
    ]
}

fn load_dialog_rules(rvt_home: &Path) -> Vec<DialogRule> {
    let path = rvt_home.join("dialog-rules.json");
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(rules) = serde_json::from_str::<Vec<DialogRule>>(&text) {
            return rules;
        }
    }
    default_dialog_rules()
}

pub fn user_config_path(rvt_home: &Path) -> PathBuf {
    rvt_home.join("config.json")
}

pub fn load_pill_position(rvt_home: &Path) -> PillPosition {
    let path = user_config_path(rvt_home);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(settings) = serde_json::from_str::<UserSettings>(&text) {
            return settings.pill_position;
        }
    }
    PillPosition::default()
}

pub fn save_pill_position(rvt_home: &Path, pos: PillPosition) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(rvt_home)?;
    let path = user_config_path(rvt_home);
    let mut settings = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<UserSettings>(&t).ok())
        .unwrap_or_default();
    settings.pill_position = pos;
    let json = serde_json::to_string_pretty(&settings)?;
    std::fs::write(&path, json)?;
    Ok(path)
}
