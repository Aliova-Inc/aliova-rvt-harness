---
name: rvt
description: Drive Autodesk Revit 2024–2027 (2020–2023 experimental) safely from AI agents using the rvt harness CLI — automatic locking, multi-instance pooling, unloadable C# script execution, memory protection, central-model conflict prevention, and a tamper-evident blame ledger.
---

# rvt — Revit Agent Harness Skill

Use `rvt` whenever you need to inspect, query, edit, save, or sync Autodesk Revit 2024–2027 models on a Windows workstation.

**Revit 2020–2023 are experimental.** They compile against each year's API but have not been verified on a live Revit. When `rvt installs` or `rvt instance ls` shows `"experimental": true`, tell the user before you write to a model, work on a copy first, and do not sync to central until the user agrees. See "Scripts for Revit 2020–2023" below.

## Core Workflow

1. **Check workstation & active sessions first (zero side effects):**
   ```powershell
   rvt doctor
   rvt installs
   rvt status
   ```
2. **Inspect `.rvt` metadata without launching Revit:**
   ```powershell
   rvt file info "C:\Models\Project.rvt"
   ```
   This reads `BasicFileInfo` directly via OLE/CFB to check the saved-in Revit year, worksharing mode, and central path before opening anything.

3. **Start an agent session** (enables session-scoped memory reuse, automatic parent-process liveness cleanup, and clear ledger attribution):
   ```powershell
   $env:RVT_AGENT = "claude"
   $sess = (rvt session start --name "wall-cleanup" --ttl 15m | ConvertFrom-Json).result.session_id
   $env:RVT_SESSION = $sess
   ```

4. **Open a model** (auto-launches Revit if needed and waits until ready; defaults to background document; routes automatically if already open; never opens the same central twice):
   ```powershell
   $opened = rvt open "C:\Models\Project.rvt" --wait 180s | ConvertFrom-Json
   $docId = $opened.doc.id        # also available at $opened.result.id
   # Use --ui only when view capture or UI selection is required
   # Use --detach to inspect a detached copy without claiming the central
   # Or launch a warm hidden instance explicitly and wait until ready:
   rvt instance launch --year 2026 --hidden --wait-ready 120s
   ```

5. **Run C# scripts, query, or visually verify via view screenshots** (works headlessly under `/runhidden` too!):
   ```powershell
   rvt query $docId --category Walls --params Mark,Level
   rvt exec --doc $docId --read-only --code 'ctx.Output["title"] = ctx.Document.Title;'
   rvt run .\scripts\CleanMarks.cs --doc $docId --dry-run
   rvt run .\scripts\CleanMarks.cs --doc $docId
   # Pass --no-tx-group when a script calls Document.Save/SaveAs/Close/LoadFamily/EditFamily directly:
   rvt run .\scripts\BuildFamily.cs --doc $docId --no-tx-group
   rvt screenshot $docId --view "Level 1" --out check.png --width 1600
   rvt screenshot $docId --view "{3D}" --isolate 12345,12346 --section-box --out isolated.png
   ```

   Configure the desktop Aliova Activity Pill indicator position anytime:
   ```powershell
   rvt overlay --position top          # top | right-middle | left-middle | tray | off
   rvt overlay --preview 10            # preview live pill for 10 seconds
   ```
   > **Desktop broker note:** If agents run inside a sandboxed hidden Win32 desktop (`rvt doctor` reports `broker_desktop != "Default"`), start `rvt daemon` once from a normal user PowerShell window — or run `rvt install --autostart` so Windows starts `%LOCALAPPDATA%\rvt\bin\rvt.exe daemon` automatically on `WinSta0\Default`. Sandboxed agents connect seamlessly over `\\.\pipe\rvt-broker-v1` and the Activity Pill stays visible on your interactive monitor.

6. **Use explicit leases for multi-step atomic work:**
   ```powershell
   $lease = (rvt lease acquire $docId --write --wait 120s | ConvertFrom-Json).result.lease_id
   # ... multiple rvt run / save / sync steps ...
   rvt lease release $lease
   ```

7. **Save, sync, audit, stop instances, and end session:**
   ```powershell
   rvt save $docId
   rvt save $docId --preview-view "{3D}"      # sets SaveOptions.PreviewViewId (ideal for .rfa thumbnails)
   rvt sync $docId --comment "Updated wall marks"
   rvt log --limit 20                         # compact summary (pass --verbose for full element arrays)
   rvt blame <uniqueId> --doc $docId
   rvt ledger verify
   rvt instance stop @2026 --force            # accepts PID, instance_id, or @<year>
   rvt session end
   ```

## Common JSON Response Paths

Every `rvt` command writes a single JSON object to stdout (`{ "ok": true|false, ... }`):

| Command | Key Field Path(s) |
| --- | --- |
| `rvt session start` | `.result.session_id` |
| `rvt open <path>` | `.doc.id` (and `.result.id`), `.doc.title`, `.doc.is_family`, `.instance.pid` |
| `rvt exec` / `rvt run` | `.run_id`, `.result.<key>` (each key from `ctx.Output["key"]`), `.changes.{added,modified,deleted}` |
| `rvt query` | `.result.elements[]`, `.result.count` |
| `rvt screenshot` | `.result.path`, `.result.view_name`, `.result.bytes` |
| `rvt save` | `.result.saved`, `.result.preview_view_name` |
| `rvt instance launch` | `.result.pid`, `.result.instance_id`, `.result.ready` |
| `rvt log` | `.result[]` (compact: `entry_id`, `title`, `ok`, `duration_ms`, `changes`, `tx_names`) |
| Errors (`ok: false`) | `.error.code`, `.error.message`, `.error.diagnostics[]` |

## Writing Scripts for `rvt run`

Define a public class with `Run(RvtContext ctx)` (with `using Autodesk.Revit.DB; using RvtHarness.Host;` — snippet mode in `rvt exec` adds these automatically):
- `ctx.UIApplication`, `ctx.Application`, `ctx.Document`: full Revit API access.
- `ctx.Scope`: **always** register event subscriptions (`ctx.Scope.SubscribeIdling(...)`), `IUpdater`s (`ctx.Scope.Register(updater)`), and timers (`ctx.Scope.Timer(...)`) through `ctx.Scope` so they clean up automatically and never pin collectible memory.
- `ctx.Output["key"] = value`: structured JSON output returned on stdout at `.result.<key>`.
- `ctx.SessionState["key"]`: notebook-style state shared across runs in the same session, freed when `rvt session end` runs.
- By default, mutating runs are wrapped in a `TransactionGroup` named `rvt <run-id> · <agent>: <title>`. Throwing rolls back the entire run cleanly. Pass `--read-only` for read-only inspection or `--no-tx-group` for scripts that call `Document.Save`, `SaveAs`, `Close`, `EditFamily`, or `LoadFamily`.
- On Revit 2020–2024 (`RunAndCollect`), avoid `[ThreadStatic]`, `[ContextStatic]`, and `ContextBoundObject`.

### Scripts for Revit 2020–2023

Scripts compile against the target year's own API, so a call that year doesn't have fails with `compile_error` before anything reaches Revit. The usual differences:

| Need | 2020 | 2021 | 2022 | 2023 | 2024+ |
| --- | --- | --- | --- | --- | --- |
| Numeric element ID | `id.IntegerValue` | `id.IntegerValue` | `id.IntegerValue` | `id.IntegerValue` | `id.Value` (64-bit) |
| Units | `DisplayUnitType` | either | `UnitTypeId` | `UnitTypeId` | `UnitTypeId` |
| Parameter data type | `ParameterType` | `ParameterType` | either | `SpecTypeId` | `SpecTypeId` |
| Create a floor | `doc.Create.NewFloor` | `doc.Create.NewFloor` | either | `Floor.Create` | `Floor.Create` |
| Create a ceiling | not available | not available | `Ceiling.Create` | `Ceiling.Create` | `Ceiling.Create` |

## Error Handling Rules

| Error Code | Action |
| --- | --- |
| `lease_timeout` / `doc_locked` | Respect the named holder; retry later or work on another document |
| `central_in_use` | Route commands to the instance already holding that central, or use `--detach` |
| `blocked_by_dialog` | Report the dialog title to the user; do not retry blindly |
| `memory_refused` | Wait `retry_after_secs` before retrying |
| `version_mismatch` | Target the matching Revit year or confirm `--allow-upgrade` |
| `compile_error` | Inspect `diagnostics` (line/column/message) and fix the C# source |
| `script_error` | The `TransactionGroup` rolled back automatically; fix and rerun |
