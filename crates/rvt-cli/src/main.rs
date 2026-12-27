mod install;
mod mcp;

use anyhow::{anyhow, Result};
use chrono::{Duration as ChronoDuration, Utc};
use clap::{Parser, Subcommand};
use rvt_broker::config::BrokerConfig;
use rvt_broker::pipe::send_broker_request;
use rvt_broker::{make_caller_context, ping_broker, Broker};
use rvt_cfb::inspect_rvt_file;
use rvt_protocol::{BrokerCommand, BrokerRequest, BrokerResponse, LeaseMode, PressureLevel};
use rvt_win32::discover_revit_installs;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "rvt",
    version,
    about = "rvt — Revit Agent Harness (multi-agent broker, locking, memory protection & blame ledger for Revit 2024–2027; 2020–2023 experimental)"
)]
struct Cli {
    /// Override agent label (or set RVT_AGENT)
    #[arg(long, global = true, env = "RVT_AGENT")]
    agent: Option<String>,

    /// Override session ID (or set RVT_SESSION)
    #[arg(long, global = true, env = "RVT_SESSION")]
    session: Option<String>,

    /// Pretty-print JSON output
    #[arg(long, global = true)]
    pretty: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Unpack add-ins & compile server to %LOCALAPPDATA%\rvt, write per-user manifests, and pre-approve CodeSigning
    Install {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        addins_root: Option<PathBuf>,
        #[arg(long)]
        no_registry: bool,
        /// Register HKCU Run autostart for `%LOCALAPPDATA%\rvt\bin\rvt.exe daemon` on the interactive Windows desktop
        #[arg(long)]
        autostart: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove per-user RvtHost .addin manifests (and HKCU autostart entry unless --no-registry)
    Uninstall {
        #[arg(long)]
        addins_root: Option<PathBuf>,
        #[arg(long)]
        no_registry: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Verify Revit installations, add-in approvals, compile server, broker, and unguarded instances
    Doctor,
    /// List installed Revit 2020–2027 versions on this workstation (2020–2023 are experimental)
    Installs,
    /// Inspect .rvt/.rfa files without launching Revit
    File {
        #[command(subcommand)]
        action: FileAction,
    },
    /// Show memory pressure, instances, sessions, leases, central claims, and open dialogs
    Status {
        #[arg(long)]
        watch: bool,
    },
    /// Manage agent sessions (TTL + parent process liveness + collectible code contexts)
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Open a Revit model (defaults to background document; routes if already open)
    Open {
        model: String,
        #[arg(long, conflicts_with = "ui")]
        background: bool,
        #[arg(long)]
        ui: bool,
        #[arg(long)]
        detach: bool,
        #[arg(long)]
        readonly: bool,
        #[arg(long)]
        allow_upgrade: bool,
        #[arg(long)]
        year: Option<u16>,
        #[arg(long, default_value = "120s")]
        wait: String,
    },
    /// Compile and run a C# script file inside Revit
    Run {
        script: PathBuf,
        #[arg(long)]
        doc: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        args: Option<String>,
        #[arg(long, default_value = "120s")]
        timeout: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        read_only: bool,
        /// Do not wrap the script in an outer TransactionGroup (required for Save/SaveAs/Close/LoadFamily/EditFamily)
        #[arg(long)]
        no_tx_group: bool,
        #[arg(long, default_value = "120s")]
        wait: String,
    },
    /// Compile and execute inline C# code inside Revit
    Exec {
        #[arg(long)]
        code: String,
        #[arg(long)]
        doc: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        args: Option<String>,
        #[arg(long, default_value = "120s")]
        timeout: String,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        read_only: bool,
        /// Do not wrap the script in an outer TransactionGroup (required for Save/SaveAs/Close/LoadFamily/EditFamily)
        #[arg(long)]
        no_tx_group: bool,
        #[arg(long, default_value = "120s")]
        wait: String,
    },
    /// Query elements by category and parameter names
    Query {
        doc: String,
        #[arg(long)]
        category: String,
        #[arg(long, value_delimiter = ',')]
        params: Vec<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long, default_value = "60s")]
        wait: String,
    },
    /// Export a fast PNG screenshot of a specific Revit view (works headlessly under /runhidden)
    Screenshot {
        doc: String,
        /// View name, ElementId, or UniqueId (omitted: active view, else first FloorPlan/3D view)
        #[arg(long)]
        view: Option<String>,
        /// Output PNG path (omitted: %LOCALAPPDATA%\rvt\screenshots\<doc>_<view>_<ts>.png)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Target pixel width/size for FitToPage export (256..8192)
        #[arg(long, default_value_t = 1600)]
        width: u32,
        /// Comma-separated ElementIds or UniqueIds to temporarily isolate (rolled back after export)
        #[arg(long, value_delimiter = ',')]
        isolate: Vec<String>,
        /// When exporting a 3D view with --isolate, fit a temporary section box around isolated elements
        #[arg(long)]
        section_box: bool,
        #[arg(long, default_value = "60s")]
        wait: String,
    },
    /// Configure or preview the Aliova Activity Pill overlay position
    Overlay {
        /// Position: top, right-middle, left-middle, tray, or off
        #[arg(long)]
        position: Option<String>,
        /// Preview the live floating pill on screen for N seconds even when no Revit instance is open
        #[arg(long)]
        preview: Option<u64>,
        /// Render a static PNG preview of the Aliova Activity Pill to a file (no broker needed)
        #[arg(long)]
        render_png: Option<PathBuf>,
    },
    /// Save an open Revit document (optionally setting SaveOptions.PreviewViewId for thumbnails)
    Save {
        doc: String,
        /// Optional view name, ElementId, or UniqueId to save as the document thumbnail (SaveOptions.PreviewViewId)
        #[arg(long)]
        preview_view: Option<String>,
        #[arg(long, default_value = "120s")]
        wait: String,
    },
    /// Synchronize a workshared Revit document with central
    Sync {
        doc: String,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        compact: bool,
        #[arg(long, default_value = "180s")]
        wait: String,
    },
    /// Close an open Revit document
    Close {
        doc: String,
        #[arg(long)]
        save: bool,
        #[arg(long, default_value = "60s")]
        wait: String,
    },
    /// Manage explicit document read/write leases
    Lease {
        #[command(subcommand)]
        action: LeaseAction,
    },
    /// Manage Revit instances in the pool
    Instance {
        #[command(subcommand)]
        action: InstanceAction,
    },
    /// Show every agent run and human transaction that touched an element (oldest first)
    Blame {
        element: String,
        #[arg(long)]
        doc: Option<String>,
    },
    /// Show recent provenance ledger entries (compact summary by default; pass --verbose for full payloads)
    Log {
        #[arg(long)]
        doc: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Include full per-element transaction arrays and raw result JSON
        #[arg(long)]
        verbose: bool,
    },
    /// Show full run details including script source, timings, lease, and sync attribution
    Show { run_id: String },
    /// Show element and parameter changes for a run
    Diff { run_id: String },
    /// Verify or export the tamper-evident provenance ledger
    Ledger {
        #[command(subcommand)]
        action: LedgerAction,
    },
    /// Install the rvt agent skill for Claude Code / Codex
    Skill {
        #[command(subcommand)]
        action: SkillAction,
    },
    /// Run the optional MCP stdio front end over the broker
    Mcp,
    /// Run the long-lived rvtd broker daemon in the foreground
    Daemon {
        #[arg(long)]
        no_monitors: bool,
    },
}

#[derive(Subcommand)]
enum FileAction {
    /// Inspect an .rvt/.rfa file's BasicFileInfo stream without launching Revit
    Info { model: PathBuf },
}

#[derive(Subcommand)]
enum SessionAction {
    Start {
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "15m")]
        ttl: String,
    },
    End {
        #[arg(long)]
        id: Option<String>,
    },
    Ls,
}

#[derive(Subcommand)]
enum LeaseAction {
    Acquire {
        doc: String,
        #[arg(long, conflicts_with = "write")]
        read: bool,
        #[arg(long)]
        write: bool,
        #[arg(long, default_value = "120s")]
        wait: String,
        #[arg(long, default_value = "15m")]
        ttl: String,
    },
    Renew {
        lease_id: String,
        #[arg(long, default_value = "15m")]
        ttl: String,
    },
    Release {
        lease_id: String,
    },
    Ls,
}

#[derive(Subcommand)]
enum InstanceAction {
    Ls,
    Launch {
        #[arg(long)]
        year: u16,
        #[arg(long)]
        hidden: bool,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        force: bool,
        /// Wait until Revit finishes starting up and registers ready with the broker (default 120s if no duration given)
        #[arg(long, num_args = 0..=1, default_missing_value = "120s")]
        wait_ready: Option<String>,
    },
    Recycle {
        /// Target PID, instance_id, or @<year>
        target: String,
    },
    Stop {
        /// Target PID, instance_id, or @<year>
        target: String,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum LedgerAction {
    Verify,
    Export {
        #[arg(long)]
        jsonl: bool,
    },
}

#[derive(Subcommand)]
enum SkillAction {
    Install {
        #[arg(long, value_delimiter = ',', default_value = "claude")]
        agent: Vec<String>,
        #[arg(long)]
        target: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let pretty = cli.pretty || std::io::stdout().is_terminal();

    let exit_code = match run(cli, pretty).await {
        Ok(code) => code,
        Err(e) => {
            let err_json = serde_json::json!({
                "ok": false,
                "error": { "code": "internal_error", "message": e.to_string() }
            });
            print_json(&err_json, pretty);
            1
        }
    };
    std::process::exit(exit_code);
}

async fn run(cli: Cli, pretty: bool) -> Result<i32> {
    let cfg = BrokerConfig::default();

    match cli.command {
        Commands::Overlay {
            position,
            preview,
            render_png: Some(png_path),
        } => {
            let pos: rvt_protocol::PillPosition = match position.as_deref() {
                Some(p) => p.parse().map_err(|e: String| anyhow!(e))?,
                None => rvt_broker::config::load_pill_position(&cfg.rvt_home),
            };
            let snap = rvt_win32::OverlaySnapshot {
                position: pos,
                visible: true,
                busy: true,
                blocked: false,
                pressure_warn: false,
                headline: "Revit 2026 hidden · 1.1 GB".to_string(),
                detail: format!("Running: Export screenshot ({})", pos.as_str()),
                active_instances: 1,
                managed_pids: vec![12345],
            };
            rvt_win32::render_pill_preview_png(&snap, 0.85, &png_path)?;
            let bytes = std::fs::metadata(&png_path).map(|m| m.len()).unwrap_or(0);
            print_json(
                &serde_json::json!({
                    "ok": true,
                    "position": pos,
                    "path": png_path.to_string_lossy(),
                    "bytes": bytes,
                    "preview_secs": preview
                }),
                cli.pretty,
            );
            return Ok(0);
        }

        Commands::Daemon { no_monitors } => {
            let mut dcfg = cfg;
            if no_monitors {
                dcfg.enable_background_monitors = false;
            }
            let broker = Broker::new(dcfg)?;
            broker.run_server().await?;
            return Ok(0);
        }

        Commands::Install {
            root,
            addins_root,
            no_registry,
            autostart,
            dry_run,
        } => {
            let opts = install::InstallOptions::from_defaults(
                root,
                addins_root,
                no_registry,
                autostart,
                dry_run,
            );
            let rep = install::run_install(&opts)?;
            print_json(&serde_json::to_value(rep)?, pretty);
            return Ok(0);
        }

        Commands::Uninstall {
            addins_root,
            no_registry,
            dry_run,
        } => {
            let opts =
                install::InstallOptions::from_defaults(None, addins_root, no_registry, false, dry_run);
            let rep = install::run_uninstall(&opts)?;
            print_json(&rep, pretty);
            return Ok(0);
        }

        Commands::Doctor => {
            let rep = install::run_doctor(&cfg).await;
            let code = if rep.ok { 0 } else { 1 };
            print_json(&serde_json::to_value(rep)?, pretty);
            return Ok(code);
        }

        Commands::Installs => {
            let installs = discover_revit_installs(cfg.addins_root_override.as_deref());
            print_json(&serde_json::json!({ "ok": true, "installs": installs }), pretty);
            return Ok(0);
        }

        Commands::File {
            action: FileAction::Info { model },
        } => {
            let info = inspect_rvt_file(&model)?;
            print_json(&serde_json::json!({ "ok": true, "file": info }), pretty);
            return Ok(0);
        }

        Commands::Skill {
            action: SkillAction::Install { agent, target },
        } => {
            let rep = install::install_skill(&agent, target.as_deref())?;
            print_json(&rep, pretty);
            return Ok(0);
        }

        Commands::Mcp => {
            ensure_broker_running(&cfg).await?;
            mcp::run_mcp_stdio(&cfg).await?;
            return Ok(0);
        }

        Commands::Status { watch: true } => {
            ensure_broker_running(&cfg).await?;
            loop {
                let resp = call_broker(&cfg, &cli.session, &cli.agent, BrokerCommand::Status, 10).await?;
                print_json(&serde_json::to_value(&resp)?, false);
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }

        other => {
            ensure_broker_running(&cfg).await?;
            let (cmd, rpc_timeout_secs, raw_jsonl) = build_broker_command(other, &cli.session)?;
            let resp = call_broker(&cfg, &cli.session, &cli.agent, cmd, rpc_timeout_secs).await?;

            if resp.machine.pressure >= PressureLevel::Red {
                eprintln!(
                    "[rvt] WARNING: machine pressure={:?} avail={:.2}GB load={}% warnings={:?}",
                    resp.machine.pressure,
                    resp.machine.avail_gb,
                    resp.machine.memory_load_pct,
                    resp.machine.warnings
                );
            }

            if raw_jsonl && resp.ok {
                if let Some(jsonl) = resp
                    .result
                    .as_ref()
                    .and_then(|v| v.get("jsonl"))
                    .and_then(|v| v.as_str())
                {
                    println!("{jsonl}");
                    return Ok(0);
                }
            }

            print_json(&serde_json::to_value(&resp)?, pretty);
            if resp.ok {
                Ok(0)
            } else {
                let code = resp
                    .error
                    .as_ref()
                    .map(|e| e.code.exit_code())
                    .unwrap_or(1);
                Ok(code)
            }
        }
    }
}

fn build_broker_command(
    cmd: Commands,
    session_opt: &Option<String>,
) -> Result<(BrokerCommand, u64, bool)> {
    match cmd {
        Commands::Status { .. } => Ok((BrokerCommand::Status, 15, false)),
        Commands::Session { action } => match action {
            SessionAction::Start { name, ttl } => Ok((
                BrokerCommand::SessionStart {
                    name,
                    ttl_secs: parse_duration_secs(&ttl)?,
                },
                15,
                false,
            )),
            SessionAction::End { id } => {
                let sid = id
                    .or_else(|| session_opt.clone())
                    .or_else(|| std::env::var("RVT_SESSION").ok())
                    .ok_or_else(|| anyhow!("Provide --id <session_id> or set RVT_SESSION"))?;
                Ok((BrokerCommand::SessionEnd { session_id: sid }, 15, false))
            }
            SessionAction::Ls => Ok((BrokerCommand::SessionList, 15, false)),
        },
        Commands::Open {
            model,
            ui,
            detach,
            readonly,
            allow_upgrade,
            year,
            wait,
            ..
        } => {
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Open {
                    model_path: model,
                    ui,
                    detach,
                    readonly,
                    allow_upgrade,
                    year,
                    wait_secs: w,
                },
                w + 180,
                false,
            ))
        }
        Commands::Run {
            script,
            doc,
            title,
            args,
            timeout,
            dry_run,
            read_only,
            no_tx_group,
            wait,
        } => {
            let source = std::fs::read_to_string(&script)
                .map_err(|e| anyhow!("Failed to read script '{}': {e}", script.display()))?;
            let args_json = match args {
                Some(s) => Some(serde_json::from_str(&s)?),
                None => None,
            };
            let t = parse_duration_secs(&timeout)?;
            let w = parse_duration_secs(&wait)?;
            let inferred_title = title.or_else(|| {
                script
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            });
            Ok((
                BrokerCommand::Run {
                    doc,
                    source,
                    snippet_mode: false,
                    title: inferred_title,
                    args: args_json,
                    timeout_secs: t,
                    dry_run,
                    read_only,
                    no_tx_group,
                    wait_secs: w,
                },
                t + w + 30,
                false,
            ))
        }
        Commands::Exec {
            code,
            doc,
            title,
            args,
            timeout,
            dry_run,
            read_only,
            no_tx_group,
            wait,
        } => {
            let args_json = match args {
                Some(s) => Some(serde_json::from_str(&s)?),
                None => None,
            };
            let t = parse_duration_secs(&timeout)?;
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Run {
                    doc,
                    source: code,
                    snippet_mode: true,
                    title: title.or_else(|| Some("exec".into())),
                    args: args_json,
                    timeout_secs: t,
                    dry_run,
                    read_only,
                    no_tx_group,
                    wait_secs: w,
                },
                t + w + 30,
                false,
            ))
        }
        Commands::Query {
            doc,
            category,
            params,
            limit,
            wait,
        } => {
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Query {
                    doc,
                    category,
                    params,
                    limit,
                    wait_secs: w,
                },
                w + 90,
                false,
            ))
        }
        Commands::Screenshot {
            doc,
            view,
            out,
            width,
            isolate,
            section_box,
            wait,
        } => {
            let w = parse_duration_secs(&wait)?;
            let out_path = out.map(|p| {
                if p.is_absolute() {
                    p.to_string_lossy().into_owned()
                } else {
                    std::env::current_dir()
                        .unwrap_or_default()
                        .join(p)
                        .to_string_lossy()
                        .into_owned()
                }
            });
            Ok((
                BrokerCommand::Screenshot {
                    doc,
                    view,
                    out_path,
                    width,
                    isolate_ids: isolate,
                    section_box,
                    wait_secs: w,
                },
                w + 120,
                false,
            ))
        }
        Commands::Overlay {
            position,
            preview,
            render_png: _,
        } => {
            let parsed = match position {
                Some(p) => Some(p.parse::<rvt_protocol::PillPosition>().map_err(|e| anyhow!(e))?),
                None => None,
            };
            Ok((
                BrokerCommand::Overlay {
                    position: parsed,
                    preview_secs: preview,
                },
                15,
                false,
            ))
        }
        Commands::Save {
            doc,
            preview_view,
            wait,
        } => {
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Save {
                    doc,
                    preview_view,
                    wait_secs: w,
                },
                w + 300,
                false,
            ))
        }
        Commands::Sync {
            doc,
            comment,
            compact,
            wait,
        } => {
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Sync {
                    doc,
                    comment,
                    compact,
                    wait_secs: w,
                },
                w + 300,
                false,
            ))
        }
        Commands::Close { doc, save, wait } => {
            let w = parse_duration_secs(&wait)?;
            Ok((
                BrokerCommand::Close {
                    doc,
                    save,
                    wait_secs: w,
                },
                w + 90,
                false,
            ))
        }
        Commands::Lease { action } => match action {
            LeaseAction::Acquire {
                doc,
                read,
                write,
                wait,
                ttl,
            } => {
                let mode = if write || !read {
                    LeaseMode::Write
                } else {
                    LeaseMode::Read
                };
                let w = parse_duration_secs(&wait)?;
                let t = parse_duration_secs(&ttl)?;
                Ok((
                    BrokerCommand::LeaseAcquire {
                        doc,
                        mode,
                        wait_secs: w,
                        ttl_secs: t,
                    },
                    w + 15,
                    false,
                ))
            }
            LeaseAction::Renew { lease_id, ttl } => Ok((
                BrokerCommand::LeaseRenew {
                    lease_id,
                    ttl_secs: parse_duration_secs(&ttl)?,
                },
                15,
                false,
            )),
            LeaseAction::Release { lease_id } => {
                Ok((BrokerCommand::LeaseRelease { lease_id }, 15, false))
            }
            LeaseAction::Ls => Ok((BrokerCommand::LeaseList, 15, false)),
        },
        Commands::Instance { action } => match action {
            InstanceAction::Ls => Ok((BrokerCommand::InstanceList, 15, false)),
            InstanceAction::Launch {
                year,
                hidden,
                language,
                force,
                wait_ready,
            } => {
                let wait_ready_secs = match wait_ready {
                    Some(s) => Some(parse_duration_secs(&s)?),
                    None => None,
                };
                let rpc_timeout = wait_ready_secs.map(|w| w + 60).unwrap_or(30);
                Ok((
                    BrokerCommand::InstanceLaunch {
                        year,
                        hidden,
                        language,
                        force,
                        wait_ready_secs,
                    },
                    rpc_timeout,
                    false,
                ))
            }
            InstanceAction::Recycle { target } => {
                Ok((BrokerCommand::InstanceRecycle { target }, 60, false))
            }
            InstanceAction::Stop { target, force } => {
                Ok((BrokerCommand::InstanceStop { target, force }, 45, false))
            }
        },
        Commands::Blame { element, doc } => Ok((
            BrokerCommand::Blame {
                element_ref: element,
                doc,
            },
            30,
            false,
        )),
        Commands::Log {
            doc,
            agent,
            since,
            limit,
            verbose,
        } => {
            let since_dt = match since {
                Some(s) => {
                    let secs = parse_duration_secs(&s)?;
                    Some(Utc::now() - ChronoDuration::seconds(secs as i64))
                }
                None => None,
            };
            Ok((
                BrokerCommand::Log {
                    doc,
                    agent,
                    since: since_dt,
                    limit,
                    verbose,
                },
                30,
                false,
            ))
        }
        Commands::Show { run_id } => Ok((BrokerCommand::Show { run_id }, 30, false)),
        Commands::Diff { run_id } => Ok((BrokerCommand::Diff { run_id }, 30, false)),
        Commands::Ledger { action } => match action {
            LedgerAction::Verify => Ok((BrokerCommand::LedgerVerify, 60, false)),
            LedgerAction::Export { jsonl } => Ok((BrokerCommand::LedgerExport, 60, jsonl)),
        },
        _ => unreachable!(),
    }
}

async fn ensure_broker_running(cfg: &BrokerConfig) -> Result<()> {
    if ping_broker(&cfg.broker_pipe).await.unwrap_or(false) {
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    rvt_win32::spawn_detached_no_inherit(&exe, &["daemon".to_string()], &[], true)?;

    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if ping_broker(&cfg.broker_pipe).await.unwrap_or(false) {
            return Ok(());
        }
    }
    Err(anyhow!(
        "Failed to connect to rvtd broker on '{}'",
        cfg.broker_pipe
    ))
}

async fn call_broker(
    cfg: &BrokerConfig,
    session: &Option<String>,
    agent: &Option<String>,
    command: BrokerCommand,
    timeout_secs: u64,
) -> Result<BrokerResponse> {
    let req = BrokerRequest {
        request_id: Uuid::new_v4().simple().to_string(),
        caller: make_caller_context(session.clone(), agent.clone()),
        command,
    };
    send_broker_request(&cfg.broker_pipe, &req, Duration::from_secs(timeout_secs)).await
}

fn print_json(value: &serde_json::Value, pretty: bool) {
    let text = if pretty {
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
    } else {
        serde_json::to_string(value).unwrap_or_else(|_| "{}".into())
    };
    println!("{text}");
}

pub fn parse_duration_secs(raw: &str) -> Result<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(num) = s.strip_suffix("ms") {
        let ms: u64 = num.parse()?;
        return Ok((ms + 999) / 1000);
    }
    if let Some(num) = s.strip_suffix('s') {
        return Ok(num.parse()?);
    }
    if let Some(num) = s.strip_suffix('m') {
        return Ok(num.parse::<u64>()? * 60);
    }
    if let Some(num) = s.strip_suffix('h') {
        return Ok(num.parse::<u64>()? * 3600);
    }
    if let Some(num) = s.strip_suffix('d') {
        return Ok(num.parse::<u64>()? * 86400);
    }
    Ok(s.parse()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parser_handles_units() {
        assert_eq!(parse_duration_secs("120s").unwrap(), 120);
        assert_eq!(parse_duration_secs("15m").unwrap(), 900);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("45").unwrap(), 45);
    }

    #[test]
    fn isolated_install_and_uninstall_never_touch_real_revit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("rvt-home");
        let addins = tmp.path().join("Addins");
        let opts = install::InstallOptions::from_defaults(
            Some(home.clone()),
            Some(addins.clone()),
            true,
            false,
            false,
        );
        let rep = install::run_install(&opts).unwrap();
        assert!(rep.ok);
        assert!(home.join("dialog-rules.json").exists());
        assert!(!rep.years.is_empty());
        for y in &rep.years {
            assert!(PathBuf::from(&y.manifest_path).exists());
            let xml = std::fs::read_to_string(&y.manifest_path).unwrap();
            assert!(xml.contains(&y.addin_id));
            assert!(xml.contains("RvtHarness.Host.RvtHostApplication"));
        }

        let un = install::run_uninstall(&opts).unwrap();
        assert_eq!(un["ok"].as_bool(), Some(true));
        for y in &rep.years {
            assert!(!PathBuf::from(&y.manifest_path).exists());
        }
    }
}
