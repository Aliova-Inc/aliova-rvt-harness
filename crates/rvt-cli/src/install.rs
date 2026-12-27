#[cfg(not(feature = "bundle-payloads"))]
use anyhow::Context;
use anyhow::{anyhow, Result};
use rvt_broker::config::{default_dialog_rules, discover_rvtc_path, BrokerConfig};
use rvt_protocol::{addin_id_for_year, is_experimental_year, SUPPORTED_YEARS};
use rvt_win32::{
    check_addin_approval, check_autostart_broker, current_desktop_name, discover_revit_installs,
    ensure_trusted_publisher_from_file, inspect_authenticode_signature, remove_autostart_broker,
    running_revit_pids, set_addin_approval, set_autostart_broker, AuthenticodeInfo,
};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[cfg(feature = "bundle-payloads")]
const EMBEDDED_PAYLOAD_ZIP: &[u8] = include_bytes!("../payloads/rvt-payloads.zip");

const EMBEDDED_SKILL_MD: &str = include_str!("../../../skill/SKILL.md");

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub rvt_home: PathBuf,
    pub addins_root: PathBuf,
    pub skip_registry: bool,
    pub skip_cert_trust: bool,
    pub autostart: bool,
    pub dry_run: bool,
    #[allow(dead_code)]
    pub payload_source_dir: Option<PathBuf>,
}

impl InstallOptions {
    pub fn from_defaults(
        rvt_home_override: Option<PathBuf>,
        addins_root_override: Option<PathBuf>,
        skip_registry: bool,
        autostart: bool,
        dry_run: bool,
    ) -> Self {
        let cfg = BrokerConfig::default();
        let rvt_home = rvt_home_override.unwrap_or(cfg.rvt_home);
        let addins_root = addins_root_override
            .or(cfg.addins_root_override)
            .or_else(|| {
                std::env::var_os("APPDATA")
                    .map(|a| PathBuf::from(a).join("Autodesk").join("Revit").join("Addins"))
            })
            .unwrap_or_else(|| rvt_home.join("Addins"));
        let skip_reg = skip_registry || std::env::var("RVT_SKIP_REGISTRY").is_ok();
        let skip_cert = skip_reg || std::env::var("RVT_SKIP_CERT_TRUST").is_ok();
        Self {
            rvt_home,
            addins_root,
            skip_registry: skip_reg,
            skip_cert_trust: skip_cert,
            autostart,
            dry_run,
            payload_source_dir: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct YearInstallResult {
    pub year: u16,
    pub experimental: bool,
    pub addin_id: String,
    pub addin_dll: String,
    pub manifest_path: String,
    pub registry_approved: bool,
    pub signed: bool,
    pub signature_valid: bool,
    pub publisher_subject: Option<String>,
    pub publisher_thumbprint: Option<String>,
    pub trusted_publisher: bool,
    pub added_to_trusted_publisher: bool,
    pub installed: bool,
}

#[derive(Debug, Serialize)]
pub struct InstallReport {
    pub ok: bool,
    pub dry_run: bool,
    pub rvt_home: String,
    pub installed_exe: String,
    pub autostart_command: Option<String>,
    pub compiler_path: String,
    pub dialog_rules_path: String,
    pub years: Vec<YearInstallResult>,
}

pub fn render_addin_manifest(year: u16, dll_path: &Path) -> Result<String> {
    let addin_id = addin_id_for_year(year)
        .ok_or_else(|| anyhow!("unsupported Revit year {year}"))?;
    let assembly_str = dll_path.to_string_lossy();
    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8" standalone="no"?>
<RevitAddIns>
  <AddIn Type="Application">
    <Name>rvt-harness Host ({year})</Name>
    <Assembly>{assembly_str}</Assembly>
    <AddInId>{addin_id}</AddInId>
    <FullClassName>RvtHarness.Host.RvtHostApplication</FullClassName>
    <VendorId>RVTH</VendorId>
    <VendorDescription>rvt — Revit Agent Harness (MIT)</VendorDescription>
  </AddIn>
</RevitAddIns>
"#
    ))
}

fn years_to_install(discovered: &[u16]) -> Vec<u16> {
    if discovered.is_empty() {
        SUPPORTED_YEARS
            .into_iter()
            .filter(|y| !is_experimental_year(*y))
            .collect()
    } else {
        discovered.to_vec()
    }
}

pub fn run_install(opts: &InstallOptions) -> Result<InstallReport> {
    let bin_dir = opts.rvt_home.join("bin");
    let installed_exe = bin_dir.join("rvt.exe");
    let compiler_dir = opts.rvt_home.join("compiler");
    let compiler_exe = compiler_dir.join("rvtc.exe");
    let rules_path = opts.rvt_home.join("dialog-rules.json");
    let mut autostart_command = None;

    if !opts.dry_run {
        std::fs::create_dir_all(&opts.rvt_home)?;
        std::fs::create_dir_all(&bin_dir)?;
        std::fs::create_dir_all(&compiler_dir)?;

        if let Ok(cur_exe) = std::env::current_exe() {
            let same_path = cur_exe
                .to_string_lossy()
                .eq_ignore_ascii_case(&installed_exe.to_string_lossy());
            if !same_path {
                if std::fs::copy(&cur_exe, &installed_exe).is_err() && installed_exe.exists() {
                    let backup = bin_dir.join("rvt.exe.old");
                    let _ = std::fs::remove_file(&backup);
                    if std::fs::rename(&installed_exe, &backup).is_ok() {
                        let _ = std::fs::copy(&cur_exe, &installed_exe);
                    }
                }
            }
        }

        unpack_payloads(opts)?;

        if !rules_path.exists() {
            let json = serde_json::to_string_pretty(&default_dialog_rules())?;
            std::fs::write(&rules_path, json)?;
        }

        if opts.autostart && !opts.skip_registry {
            let target_exe = if installed_exe.exists() {
                installed_exe.clone()
            } else {
                std::env::current_exe().unwrap_or_else(|_| installed_exe.clone())
            };
            autostart_command = Some(set_autostart_broker(&target_exe)?);
        }
    } else if opts.autostart && !opts.skip_registry {
        autostart_command = Some(format!("\"{}\" daemon", installed_exe.display()));
    }

    let discovered: Vec<u16> = discover_revit_installs(Some(&opts.addins_root))
        .iter()
        .map(|d| d.year)
        .collect();

    let mut year_results = Vec::new();
    for year in years_to_install(&discovered) {
        let addin_id = addin_id_for_year(year).unwrap().to_string();
        let dll_path = opts
            .rvt_home
            .join("addin")
            .join(year.to_string())
            .join("RvtHost.dll");
        let manifest_dir = opts.addins_root.join(year.to_string());
        let manifest_path = manifest_dir.join("RvtHost.addin");

        let mut approved = false;
        let mut sig_info = AuthenticodeInfo::default();
        let mut added_trust = false;
        if !opts.dry_run {
            std::fs::create_dir_all(&manifest_dir)?;
            let xml = render_addin_manifest(year, &dll_path)?;
            std::fs::write(&manifest_path, xml)?;
            if !opts.skip_registry {
                set_addin_approval(year, &addin_id)?;
                approved = true;
            }
            if dll_path.exists() {
                if !opts.skip_cert_trust {
                    if let Ok(outcome) = ensure_trusted_publisher_from_file(&dll_path) {
                        sig_info = outcome.info;
                        added_trust = outcome.added_to_trusted_publisher;
                    }
                } else if let Ok(info) = inspect_authenticode_signature(&dll_path) {
                    sig_info = info;
                }
            }
        }

        year_results.push(YearInstallResult {
            year,
            experimental: is_experimental_year(year),
            addin_id,
            addin_dll: dll_path.to_string_lossy().into_owned(),
            manifest_path: manifest_path.to_string_lossy().into_owned(),
            registry_approved: approved,
            signed: sig_info.signed,
            signature_valid: sig_info.valid,
            publisher_subject: sig_info.subject,
            publisher_thumbprint: sig_info.thumbprint,
            trusted_publisher: sig_info.trusted_publisher,
            added_to_trusted_publisher: added_trust,
            installed: !opts.dry_run,
        });
    }

    Ok(InstallReport {
        ok: true,
        dry_run: opts.dry_run,
        rvt_home: opts.rvt_home.to_string_lossy().into_owned(),
        installed_exe: installed_exe.to_string_lossy().into_owned(),
        autostart_command,
        compiler_path: compiler_exe.to_string_lossy().into_owned(),
        dialog_rules_path: rules_path.to_string_lossy().into_owned(),
        years: year_results,
    })
}

pub fn run_uninstall(opts: &InstallOptions) -> Result<serde_json::Value> {
    let mut removed = Vec::new();
    for year in SUPPORTED_YEARS {
        let manifest = opts
            .addins_root
            .join(year.to_string())
            .join("RvtHost.addin");
        if manifest.exists() {
            if !opts.dry_run {
                std::fs::remove_file(&manifest)?;
            }
            removed.push(manifest.to_string_lossy().into_owned());
        }
    }
    let removed_autostart = if !opts.skip_registry && !opts.dry_run {
        remove_autostart_broker().unwrap_or(false)
    } else {
        false
    };
    Ok(serde_json::json!({
        "ok": true,
        "dry_run": opts.dry_run,
        "removed_manifests": removed,
        "removed_autostart": removed_autostart
    }))
}

#[derive(Debug, Serialize)]
pub struct YearSignatureStatus {
    pub year: u16,
    pub dll_path: String,
    pub exists: bool,
    pub signature: AuthenticodeInfo,
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub ok: bool,
    pub rvt_home: String,
    pub compiler_found: bool,
    pub compiler_path: Option<String>,
    pub broker_running: bool,
    pub current_desktop: String,
    pub broker_desktop: Option<String>,
    pub autostart_command: Option<String>,
    pub revit_installs: Vec<rvt_protocol::RevitInstall>,
    pub addin_signatures: Vec<YearSignatureStatus>,
    pub unguarded_revit_pids: Vec<u32>,
    pub warnings: Vec<String>,
}

pub async fn run_doctor(cfg: &BrokerConfig) -> DoctorReport {
    let installs = discover_revit_installs(cfg.addins_root_override.as_deref());
    let compiler = cfg
        .rvtc_path
        .clone()
        .or_else(|| discover_rvtc_path(&cfg.rvt_home));
    let broker_running = rvt_broker::ping_broker(&cfg.broker_pipe).await.unwrap_or(false);
    let current_desktop = current_desktop_name();
    let autostart_command = check_autostart_broker();
    let mut broker_desktop = None;

    let running_pids = running_revit_pids();
    let mut registered_pids = Vec::new();
    if broker_running {
        if let Ok(resp) = rvt_broker::pipe::send_broker_request(
            &cfg.broker_pipe,
            &rvt_protocol::BrokerRequest {
                request_id: uuid::Uuid::new_v4().simple().to_string(),
                caller: rvt_broker::make_caller_context(None, Some("doctor".into())),
                command: rvt_protocol::BrokerCommand::Status,
            },
            std::time::Duration::from_secs(2),
        )
        .await
        {
            if let Some(res) = resp.result {
                broker_desktop = res
                    .get("broker_desktop")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                if let Some(arr) = res.get("instances").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(pid) = item.get("pid").and_then(|p| p.as_u64()) {
                            registered_pids.push(pid as u32);
                        }
                    }
                }
            }
        }
    }
    let unguarded: Vec<u32> = running_pids
        .into_iter()
        .filter(|pid| !registered_pids.contains(pid))
        .collect();

    let mut warnings = Vec::new();
    let mut addin_signatures = Vec::new();
    if compiler.is_none() {
        warnings.push("rvtc.exe compile server not found; build dotnet/src/RvtCompiler or run `rvt install`.".into());
    }
    if let Some(ref bd) = broker_desktop {
        if !bd.eq_ignore_ascii_case("Default") {
            warnings.push(format!(
                "Broker daemon is running on hidden Win32 desktop '{bd}' instead of 'Default', so the Aliova Activity Pill will not appear on your interactive monitor and sandbox Job Objects may terminate the broker. Run `rvt install --autostart` (or start `rvt daemon` once from a normal desktop PowerShell window)."
            ));
        }
    } else if !broker_running && !current_desktop.eq_ignore_ascii_case("Default") {
        warnings.push(format!(
            "Current shell is on hidden Win32 desktop '{current_desktop}'. Auto-starting the broker here will keep the Aliova Activity Pill off your main monitor; start `rvt daemon` from a normal desktop PowerShell window or run `rvt install --autostart`."
        ));
    }
    for inst in &installs {
        if inst.experimental {
            warnings.push(format!(
                "Revit {} support is experimental: it compiles against the Revit {} API but has not been verified on a live install. Try it on a copy of a model first, and check hidden launch, add-in approval and save before relying on it.",
                inst.year, inst.year
            ));
        }
        if !inst.addin_manifest_installed {
            warnings.push(format!(
                "Revit {} add-in manifest not installed (run `rvt install` when ready).",
                inst.year
            ));
        }
        if !check_addin_approval(inst.year, &inst.addin_id).unwrap_or(false) {
            warnings.push(format!(
                "Revit {} CodeSigning pre-approval registry key not set.",
                inst.year
            ));
        }
        let dll_path = cfg
            .rvt_home
            .join("addin")
            .join(inst.year.to_string())
            .join("RvtHost.dll");
        let exists = dll_path.exists();
        let sig = if exists {
            inspect_authenticode_signature(&dll_path).unwrap_or_default()
        } else {
            AuthenticodeInfo::default()
        };
        if exists {
            if !sig.signed {
                warnings.push(format!(
                    "Revit {} RvtHost.dll is unsigned: visible launches work, but /runhidden requires signing (`scripts/build-release.ps1 -Sign`).",
                    inst.year
                ));
            } else if !sig.valid {
                warnings.push(format!(
                    "Revit {} RvtHost.dll Authenticode signature failed verification (status=0x{:08x}).",
                    inst.year, sig.verify_status
                ));
            } else if !sig.trusted_publisher {
                warnings.push(format!(
                    "Revit {} RvtHost.dll is validly signed ({}) but its cert is not yet in CurrentUser\\TrustedPublisher; run `rvt install` to trust it silently.",
                    inst.year,
                    sig.subject.as_deref().unwrap_or("unknown")
                ));
            }
        }
        addin_signatures.push(YearSignatureStatus {
            year: inst.year,
            dll_path: dll_path.to_string_lossy().into_owned(),
            exists,
            signature: sig,
        });
    }
    if !unguarded.is_empty() {
        warnings.push(format!(
            "Found {} running Revit process(es) not guarded by rvt (PIDs: {:?}). Central-model open guard does not cover instances launched without RvtHost.",
            unguarded.len(),
            unguarded
        ));
    }

    DoctorReport {
        ok: compiler.is_some(),
        rvt_home: cfg.rvt_home.to_string_lossy().into_owned(),
        compiler_found: compiler.is_some(),
        compiler_path: compiler.map(|p| p.to_string_lossy().into_owned()),
        broker_running,
        current_desktop,
        broker_desktop,
        autostart_command,
        revit_installs: installs,
        addin_signatures,
        unguarded_revit_pids: unguarded,
        warnings,
    }
}

pub fn install_skill(agents: &[String], target_override: Option<&Path>) -> Result<serde_json::Value> {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let mut installed_paths = Vec::new();
    if let Some(target) = target_override {
        let dir = target.join("rvt");
        std::fs::create_dir_all(&dir)?;
        let skill_file = dir.join("SKILL.md");
        std::fs::write(&skill_file, EMBEDDED_SKILL_MD)?;
        installed_paths.push(skill_file.to_string_lossy().into_owned());
    } else {
        for agent in agents {
            let dir = match agent.trim().to_ascii_lowercase().as_str() {
                "claude" => home.join(".claude").join("skills").join("rvt"),
                "codex" => home.join(".codex").join("skills").join("rvt"),
                other => home.join(format!(".{other}")).join("skills").join("rvt"),
            };
            std::fs::create_dir_all(&dir)?;
            let skill_file = dir.join("SKILL.md");
            std::fs::write(&skill_file, EMBEDDED_SKILL_MD)?;
            installed_paths.push(skill_file.to_string_lossy().into_owned());
        }
    }

    Ok(serde_json::json!({
        "ok": true,
        "installed": installed_paths
    }))
}

fn unpack_payloads(opts: &InstallOptions) -> Result<()> {
    #[cfg(feature = "bundle-payloads")]
    {
        let cursor = std::io::Cursor::new(EMBEDDED_PAYLOAD_ZIP);
        let mut archive = zip::ZipArchive::new(cursor)?;
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let Some(enclosed) = file.enclosed_name() else {
                continue;
            };
            let out_path = opts.rvt_home.join(enclosed);
            if file.is_dir() {
                std::fs::create_dir_all(&out_path)?;
            } else {
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_file = std::fs::File::create(&out_path)?;
                std::io::copy(&mut file, &mut out_file)?;
            }
        }
        return Ok(());
    }

    #[cfg(not(feature = "bundle-payloads"))]
    {
        let repo_dotnet = opts.payload_source_dir.clone().unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|r| r.join("dotnet").join("src"))
                .unwrap_or_else(|| PathBuf::from(r"dotnet\src"))
        });

        let rvtc_src = repo_dotnet
            .join("RvtCompiler")
            .join("bin")
            .join("Release")
            .join("net48");
        if rvtc_src.exists() {
            copy_dir_recursive(&rvtc_src, &opts.rvt_home.join("compiler"))
                .context("copying rvtc compiler artifacts")?;
        }

        for year in SUPPORTED_YEARS {
            let host_src = repo_dotnet
                .join("RvtHost")
                .join("bin")
                .join("Release")
                .join(format!("revit{year}"));
            if host_src.exists() {
                copy_dir_recursive(&host_src, &opts.rvt_home.join("addin").join(year.to_string()))
                    .with_context(|| format!("copying RvtHost artifacts for Revit {year}"))?;
            }
        }
        Ok(())
    }
}

#[cfg(not(feature = "bundle-payloads"))]
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn experimental_years_are_only_installed_where_found() {
        assert_eq!(years_to_install(&[]), [2024, 2025, 2026, 2027]);
        assert_eq!(years_to_install(&[2022, 2026]), [2022, 2026]);
    }
}
