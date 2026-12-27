using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Threading;
using System.Threading.Tasks;
using Autodesk.Revit.ApplicationServices;
using Autodesk.Revit.DB;
using Autodesk.Revit.DB.Events;
using Autodesk.Revit.UI;
using Autodesk.Revit.UI.Events;
using RvtHarness.Protocol;
using RvtHarness.Runtime;

namespace RvtHarness.Host
{
    internal sealed class PendingCommand
    {
        public Dictionary<string, object?> Request { get; }
        public TaskCompletionSource<HostResponseDto> Completion { get; } =
            new TaskCompletionSource<HostResponseDto>(TaskCreationOptions.RunContinuationsAsynchronously);

        public PendingCommand(Dictionary<string, object?> request)
        {
            Request = request;
        }
    }

    internal sealed class ActiveRunCapture
    {
        public string RunId { get; }
        public List<TransactionChangeDto> Transactions { get; } = new List<TransactionChangeDto>();
        public int CapturedElementCount { get; set; }
        public const int MaxCapturedElementsPerRun = 5000;

        public ActiveRunCapture(string runId) => RunId = runId;
    }

    public sealed class RvtHostApplication : IExternalApplication, IExternalEventHandler
    {
        private readonly ConcurrentQueue<PendingCommand> _queue = new ConcurrentQueue<PendingCommand>();
        private readonly ScriptLoadEngine _scriptEngine = new ScriptLoadEngine();
        private readonly Dictionary<string, Document> _docLookup = new Dictionary<string, Document>(StringComparer.OrdinalIgnoreCase);

        private HostPipeServer? _pipeServer;
        private ExternalEvent? _externalEvent;
        private UIApplication? _uiApp;

        private string _instanceId = string.Empty;
        private string _token = string.Empty;
        private bool _managed;
        private string _brokerPipe = @"\\.\pipe\rvt-broker-v1";
        private int _revitYear;
        private string? _revitBuild;
        private bool _registered;
        private int _registerInFlight;
        private DateTime _lastRegisterAttempt = DateTime.MinValue;
        private DateTime _lastHeartbeat = DateTime.MinValue;
        private DateTime _lastMainThreadTick = DateTime.MinValue;
        private DateTime _lastUnloadVerify = DateTime.MinValue;
        private volatile string? _blockingDialogTitle;
        private volatile bool _busy;
        private volatile bool _openingDetached;
        private bool _loggedFirstIdling;
        private bool _loggedFirstExecute;
        private System.Threading.Timer? _heartbeatTimer;
        private ActiveRunCapture? _activeRun;
        private string? _logPath;
        private string? _addinFolder;

        public string GetName() => "rvt-harness Host Dispatcher";

        private void Log(string msg)
        {
            try
            {
                if (string.IsNullOrEmpty(_logPath)) return;
                File.AppendAllText(_logPath!, $"{DateTime.UtcNow:O} [pid={Process.GetCurrentProcess().Id}] {msg}{Environment.NewLine}");
            }
            catch { }
        }

        public Result OnStartup(UIControlledApplication application)
        {
            try
            {
                _addinFolder = Path.GetDirectoryName(typeof(RvtHostApplication).Assembly.Location);
                AppDomain.CurrentDomain.AssemblyResolve += OnAssemblyResolve;

                int pid = Process.GetCurrentProcess().Id;
                var logDir = Environment.GetEnvironmentVariable("RVT_LOG_DIR");
                if (string.IsNullOrWhiteSpace(logDir))
                {
                    var home = Environment.GetEnvironmentVariable("RVT_HOME");
                    if (string.IsNullOrWhiteSpace(home))
                        home = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "rvt");
                    logDir = Path.Combine(home!, "logs");
                }
                Directory.CreateDirectory(logDir!);
                _logPath = Path.Combine(logDir!, $"host-{pid}.log");

                var envId = Environment.GetEnvironmentVariable("RVT_INSTANCE_ID");
                var envToken = Environment.GetEnvironmentVariable("RVT_TOKEN");
                var envBrokerPipe = Environment.GetEnvironmentVariable("RVT_BROKER_PIPE");

                if (!string.IsNullOrWhiteSpace(envBrokerPipe))
                    _brokerPipe = envBrokerPipe!;

                if (!string.IsNullOrWhiteSpace(envId) && !string.IsNullOrWhiteSpace(envToken))
                {
                    _managed = true;
                    _instanceId = envId!;
                    _token = envToken!;
                }
                else
                {
                    _managed = false;
                    _instanceId = $"attached_{pid}_{Guid.NewGuid():N}".Substring(0, 24);
                    _token = GenerateRandomToken();
                }

                int.TryParse(application.ControlledApplication.VersionNumber, out _revitYear);
                if (_revitYear == 0) _revitYear = InferCompiledYear();
                _revitBuild = application.ControlledApplication.VersionBuild;

                Log($"OnStartup year={_revitYear} build={_revitBuild} managed={_managed} pipe={_brokerPipe} runtime={Environment.Version} appdata={Environment.GetEnvironmentVariable("APPDATA")}");

                _externalEvent = ExternalEvent.Create(this);
                _pipeServer = new HostPipeServer(pid, _token, HandlePipeRequestAsync);
                _pipeServer.Start();
                Log($"HostPipeServer listening on {_pipeServer.FullPipePath}");

                application.Idling += OnIdling;
                application.DialogBoxShowing += OnDialogBoxShowing;
                application.ControlledApplication.ApplicationInitialized += OnApplicationInitialized;
                application.ControlledApplication.DocumentChanged += OnDocumentChanged;
                application.ControlledApplication.DocumentOpening += OnDocumentOpening;
                application.ControlledApplication.DocumentOpened += OnDocumentOpened;
                application.ControlledApplication.DocumentClosed += OnDocumentClosed;

                ScheduleRegisterWithBroker(new List<DocumentSummaryDto>());

                _heartbeatTimer = new System.Threading.Timer(_ =>
                {
                    try
                    {
                        if (!_registered || _busy || !string.IsNullOrEmpty(_blockingDialogTitle))
                            return;
                        if ((DateTime.UtcNow - _lastMainThreadTick).TotalSeconds >= 4.0)
                        {
                            _externalEvent?.Raise();
                        }
                    }
                    catch { }
                }, null, TimeSpan.FromSeconds(5), TimeSpan.FromSeconds(5));

                return Result.Succeeded;
            }
            catch (Exception ex)
            {
                Log($"OnStartup ERROR: {ex}");
                return Result.Succeeded;
            }
        }

        private System.Reflection.Assembly? OnAssemblyResolve(object? sender, ResolveEventArgs args)
        {
            try
            {
                if (string.IsNullOrEmpty(_addinFolder)) return null;
                var simpleName = new System.Reflection.AssemblyName(args.Name).Name;
                if (string.IsNullOrEmpty(simpleName)) return null;
                var candidate = Path.Combine(_addinFolder!, simpleName + ".dll");
                if (File.Exists(candidate))
                    return System.Reflection.Assembly.LoadFrom(candidate);
            }
            catch { }
            return null;
        }

        private void OnApplicationInitialized(object? sender, ApplicationInitializedEventArgs e)
        {
            Log("ApplicationInitialized fired");
            if (!_registered)
                ScheduleRegisterWithBroker(new List<DocumentSummaryDto>());
        }

        public Result OnShutdown(UIControlledApplication application)
        {
            try
            {
                application.Idling -= OnIdling;
                application.DialogBoxShowing -= OnDialogBoxShowing;
                application.ControlledApplication.ApplicationInitialized -= OnApplicationInitialized;
                application.ControlledApplication.DocumentChanged -= OnDocumentChanged;
                application.ControlledApplication.DocumentOpening -= OnDocumentOpening;
                application.ControlledApplication.DocumentOpened -= OnDocumentOpened;
                application.ControlledApplication.DocumentClosed -= OnDocumentClosed;
                AppDomain.CurrentDomain.AssemblyResolve -= OnAssemblyResolve;
                Log("OnShutdown clean");
                _heartbeatTimer?.Dispose();
                _heartbeatTimer = null;
                _pipeServer?.Dispose();
                _externalEvent?.Dispose();
            }
            catch { }
            return Result.Succeeded;
        }

        private Task<HostResponseDto> HandlePipeRequestAsync(Dictionary<string, object?> req)
        {
            var cmd = MiniJson.GetObject(req, "command");
            var op = cmd != null ? MiniJson.GetString(cmd, "op") : null;

            if (op == "ping")
            {
                return Task.FromResult(new HostResponseDto
                {
                    Ok = true,
                    Result = new Dictionary<string, object?>
                    {
                        ["pong"] = true,
                        ["pid"] = Process.GetCurrentProcess().Id,
                        ["year"] = _revitYear,
                        ["managed"] = _managed,
                        ["busy"] = _busy,
                        ["blocking_dialog"] = _blockingDialogTitle
                    }
                });
            }

            if (!string.IsNullOrEmpty(_blockingDialogTitle))
            {
                return Task.FromResult(new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "blocked_by_dialog",
                    ErrorMessage = $"blocked_by_dialog: {_blockingDialogTitle}"
                });
            }

            var pending = new PendingCommand(req);
            _queue.Enqueue(pending);
            var raiseRes = _externalEvent?.Raise();
            if (raiseRes != ExternalEventRequest.Accepted && raiseRes != ExternalEventRequest.Pending)
            {
                pending.Completion.TrySetResult(new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "instance_unresponsive",
                    ErrorMessage = $"ExternalEvent.Raise returned {raiseRes}"
                });
            }

            return pending.Completion.Task;
        }

        public void Execute(UIApplication app)
        {
            if (!_loggedFirstExecute)
            {
                _loggedFirstExecute = true;
                Log("ExternalEvent.Execute fired for the first time");
            }
            _uiApp = app;
            _lastMainThreadTick = DateTime.UtcNow;
            bool ranWork = false;
            _busy = true;
            try
            {
                while (_queue.TryDequeue(out var pending))
                {
                    ranWork = true;
                    var sw = Stopwatch.StartNew();
                    HostResponseDto resp;
                    try
                    {
                        resp = DispatchOnMainThread(app, pending.Request);
                    }
                    catch (Exception ex)
                    {
                        resp = new HostResponseDto
                        {
                            Ok = false,
                            ErrorCode = "script_error",
                            ErrorMessage = ex.Message
                        };
                    }
                    resp.DurationMs = sw.ElapsedMilliseconds;
                    resp.Documents = SnapshotDocuments(app);
                    pending.Completion.TrySetResult(resp);
                }
            }
            finally
            {
                _busy = false;
            }

            SendMainThreadHeartbeat(app, force: ranWork);
            VerifyUnloadsIfDue();
        }

        private HostResponseDto DispatchOnMainThread(UIApplication uiApp, Dictionary<string, object?> req)
        {
            var cmd = MiniJson.GetObject(req, "command")
                ?? throw new InvalidOperationException("Missing command object.");
            var op = MiniJson.GetString(cmd, "op") ?? string.Empty;

            switch (op)
            {
                case "status":
                    return new HostResponseDto { Ok = true, Documents = SnapshotDocuments(uiApp) };

                case "open_document":
                    return HandleOpenDocument(uiApp, cmd);

                case "execute_script":
                    return HandleExecuteScript(uiApp, cmd);

                case "query_elements":
                    return HandleQueryElements(uiApp, cmd);

                case "export_view_image":
                    return HandleExportViewImage(uiApp, cmd);

                case "save_document":
                    return HandleSaveDocument(uiApp, cmd);

                case "sync_document":
                    return HandleSyncDocument(uiApp, cmd);

                case "close_document":
                    return HandleCloseDocument(uiApp, cmd);

                case "end_session":
                    {
                        var sessId = MiniJson.GetString(cmd, "session_id") ?? string.Empty;
                        _scriptEngine.EndSession(sessId, verifyImmediately: false);
                        return new HostResponseDto { Ok = true };
                    }

                case "shutdown":
                    if (_managed)
                    {
                        var exitCmd = RevitCommandId.LookupPostableCommandId(PostableCommand.ExitRevit);
                        if (exitCmd != null && uiApp.CanPostCommand(exitCmd))
                        {
                            Log("Posting PostableCommand.ExitRevit for clean shutdown");
                            uiApp.PostCommand(exitCmd);
                        }
                        else
                        {
                            Task.Run(async () =>
                            {
                                await Task.Delay(250).ConfigureAwait(false);
                                Environment.Exit(0);
                            });
                        }
                        return new HostResponseDto { Ok = true };
                    }
                    return new HostResponseDto
                    {
                        Ok = false,
                        ErrorCode = "invalid_request",
                        ErrorMessage = "Refusing to shut down a human-launched attached Revit instance."
                    };

                default:
                    return new HostResponseDto
                    {
                        Ok = false,
                        ErrorCode = "invalid_request",
                        ErrorMessage = $"Unknown host command '{op}'."
                    };
            }
        }

        private HostResponseDto HandleOpenDocument(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var path = MiniJson.GetString(cmd, "path") ?? string.Empty;
            bool ui = MiniJson.GetBool(cmd, "ui", false);
            bool detach = MiniJson.GetBool(cmd, "detach", false);
            bool readOnly = MiniJson.GetBool(cmd, "readonly", false);

            var mp = ModelPathUtils.ConvertUserVisiblePathToModelPath(path);
            var opts = new OpenOptions
            {
                DetachFromCentralOption = detach
                    ? DetachFromCentralOption.DetachAndPreserveWorksets
                    : DetachFromCentralOption.DoNotDetach
            };

            Document doc;
            _openingDetached = detach;
            try
            {
                if (ui)
                {
                    var uiDoc = uiApp.OpenAndActivateDocument(mp, opts, false);
                    doc = uiDoc.Document;
                }
                else
                {
                    doc = uiApp.Application.OpenDocumentFile(mp, opts);
                }
            }
            finally
            {
                _openingDetached = false;
            }

            var summary = BuildDocumentSummary(doc, isBackground: !ui, isDetached: detach, isReadonly: readOnly);
            _docLookup[summary.Id] = doc;

            return new HostResponseDto
            {
                Ok = true,
                Result = summary.ToMap()
            };
        }

        private HostResponseDto HandleExecuteScript(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var runId = MiniJson.GetString(cmd, "run_id") ?? Guid.NewGuid().ToString("N");
            var sessionId = MiniJson.GetString(cmd, "session_id");
            var agentLabel = MiniJson.GetString(cmd, "agent_label") ?? "agent";
            var title = MiniJson.GetString(cmd, "title") ?? "script";
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            var contentHash = MiniJson.GetString(cmd, "content_hash") ?? string.Empty;
            var asmB64 = MiniJson.GetString(cmd, "assembly_bytes_b64") ?? string.Empty;
            var entryType = MiniJson.GetString(cmd, "entry_type") ?? string.Empty;
            bool fallback = MiniJson.GetBool(cmd, "requires_fallback_load", false);
            bool dryRun = MiniJson.GetBool(cmd, "dry_run", false);
            bool readOnly = MiniJson.GetBool(cmd, "read_only", false);
            bool noTxGroup = MiniJson.GetBool(cmd, "no_tx_group", false);
            var leaseId = MiniJson.GetString(cmd, "lease_id");
            var leaseMode = MiniJson.GetString(cmd, "lease_mode");
            var argsObj = MiniJson.GetObject(cmd, "args_json") ?? new Dictionary<string, object?>();

            var doc = ResolveDocument(uiApp, docId);
            bool allowNoDoc = string.IsNullOrWhiteSpace(docId)
                || docId.Equals("__none__", StringComparison.OrdinalIgnoreCase)
                || docId.StartsWith("pid:", StringComparison.OrdinalIgnoreCase)
                || docId.StartsWith("@", StringComparison.OrdinalIgnoreCase);
            if (doc == null && !allowNoDoc)
            {
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "document_not_found",
                    ErrorMessage = $"Document '{docId}' is not open in this Revit instance."
                };
            }

            string? verBefore = doc != null ? GetDocVersionGuid(doc) : null;
            byte[] peBytes = Convert.FromBase64String(asmB64);

            var ctx = new RvtContext(uiApp, doc)
            {
                RunId = runId,
                AgentLabel = agentLabel,
                LeaseId = leaseId,
                LeaseMode = leaseMode,
                Args = argsObj
            };

            var capture = new ActiveRunCapture(runId);
            _activeRun = capture;

            TransactionGroup? txGroup = null;
            bool txGroupStarted = false;
            try
            {
                bool wrapTxGroup = doc != null && !doc.IsReadOnly && (dryRun || (!readOnly && !noTxGroup));
                if (wrapTxGroup)
                {
                    txGroup = new TransactionGroup(doc, $"rvt {runId} · {agentLabel}: {title}");
                    txGroup.Start();
                    txGroupStarted = true;
                }

                var execRes = _scriptEngine.Execute(
                    runId,
                    string.IsNullOrWhiteSpace(sessionId) ? null : sessionId,
                    contentHash,
                    peBytes,
                    entryType,
                    ctx,
                    requiresFallbackLoad: fallback,
                    verifyEphemeralUnloadImmediately: false);

                string? errorMsg = execRes.ErrorMessage;
                bool ok = execRes.Ok;

                if (txGroupStarted && txGroup != null && doc != null && doc.IsValidObject)
                {
                    try
                    {
                        if (txGroup.HasStarted() && !txGroup.HasEnded() && !doc.IsModifiable)
                        {
                            if (ok && !dryRun)
                                txGroup.Assimilate();
                            else
                                txGroup.RollBack();
                        }
                    }
                    catch (Exception txEx)
                    {
                        Log($"TransactionGroup finalize warning (ok={ok}, dryRun={dryRun}): {txEx.Message}");
                        if (ok)
                        {
                            ok = false;
                            errorMsg = txEx.Message;
                        }
                        else if (!string.IsNullOrEmpty(errorMsg))
                        {
                            errorMsg = $"{errorMsg} (TransactionGroup rollback note: {txEx.Message})";
                        }
                    }
                }

                string? verAfter = (doc != null && doc.IsValidObject) ? GetDocVersionGuid(doc) : null;

                return new HostResponseDto
                {
                    Ok = ok,
                    Result = execRes.Output.Count > 0 ? (object)execRes.Output : execRes.ReturnValue,
                    ErrorCode = ok ? null : "script_error",
                    ErrorMessage = errorMsg,
                    DocVersionBefore = verBefore,
                    DocVersionAfter = verAfter,
                    Transactions = capture.Transactions,
                    Pinned = execRes.Pinned,
                    PinReason = execRes.PinReason,
                    LeakedBytes = execRes.LeakedBytes
                };
            }
            catch (Exception ex)
            {
                if (txGroupStarted && txGroup != null && doc != null && doc.IsValidObject)
                {
                    try
                    {
                        if (txGroup.HasStarted() && !txGroup.HasEnded() && !doc.IsModifiable)
                            txGroup.RollBack();
                    }
                    catch { }
                }
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "script_error",
                    ErrorMessage = ex.Message,
                    DocVersionBefore = verBefore,
                    DocVersionAfter = (doc != null && doc.IsValidObject) ? GetDocVersionGuid(doc) : null,
                    Transactions = capture.Transactions
                };
            }
            finally
            {
                txGroup?.Dispose();
                _activeRun = null;
            }
        }

        private HostResponseDto HandleQueryElements(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            var categoryName = MiniJson.GetString(cmd, "category") ?? string.Empty;
            var paramNames = MiniJson.GetStringList(cmd, "params");
            int limit = MiniJson.GetInt(cmd, "limit", 500);

            var doc = ResolveDocument(uiApp, docId);
            if (doc == null)
            {
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "document_not_found",
                    ErrorMessage = $"Document '{docId}' not found."
                };
            }

            var collector = new FilteredElementCollector(doc).WhereElementIsNotElementType();
            if (TryResolveBuiltInCategory(categoryName, out var bic))
            {
                collector = collector.OfCategory(bic);
            }

            var rows = new List<Dictionary<string, object?>>();
            int totalMatched = 0;
            foreach (var elem in collector)
            {
                if (bic == BuiltInCategory.INVALID && !string.IsNullOrWhiteSpace(categoryName))
                {
                    var cname = elem.Category?.Name ?? string.Empty;
                    if (!cname.Equals(categoryName, StringComparison.OrdinalIgnoreCase)) continue;
                }

                totalMatched++;
                if (rows.Count >= limit) continue;

                var item = new Dictionary<string, object?>
                {
                    ["unique_id"] = elem.UniqueId,
                    ["element_id"] = elem.Id.ToInt64(),
                    ["name"] = elem.Name,
                    ["category"] = elem.Category?.Name
                };

                if (paramNames.Count > 0)
                {
                    var pMap = new Dictionary<string, object?>();
                    foreach (var pName in paramNames)
                    {
                        var p = elem.LookupParameter(pName);
                        pMap[pName] = p != null ? ReadParameterString(p) : null;
                    }
                    item["params"] = pMap;
                }

                rows.Add(item);
            }

            return new HostResponseDto
            {
                Ok = true,
                Result = new Dictionary<string, object?>
                {
                    ["total"] = totalMatched,
                    ["returned"] = rows.Count,
                    ["elements"] = rows
                }
            };
        }

        private HostResponseDto HandleExportViewImage(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            var viewRef = MiniJson.GetString(cmd, "view_ref");
            var outPath = MiniJson.GetString(cmd, "out_path") ?? string.Empty;
            int pixelSize = MiniJson.GetInt(cmd, "pixel_size", 1600);
            if (pixelSize < 256) pixelSize = 256;
            if (pixelSize > 8192) pixelSize = 8192;
            var isolateRefs = MiniJson.GetStringList(cmd, "isolate_ids");
            bool applySectionBox = MiniJson.GetBool(cmd, "section_box", false);

            var doc = ResolveDocument(uiApp, docId);
            if (doc == null)
            {
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "document_not_found",
                    ErrorMessage = $"Document '{docId}' not found."
                };
            }

            if (string.IsNullOrWhiteSpace(outPath))
            {
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "invalid_request",
                    ErrorMessage = "out_path is required for export_view_image."
                };
            }

            var targetView = ResolveExportView(uiApp, doc, viewRef, out var availableViews);
            if (targetView == null)
            {
                string avail = availableViews.Count > 0
                    ? string.Join(", ", availableViews.Take(20))
                    : "(none)";
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "invalid_request",
                    ErrorMessage = string.IsNullOrWhiteSpace(viewRef)
                        ? "No printable non-template view found in document."
                        : $"View '{viewRef}' not found or not printable. Sample available views: {avail}"
                };
            }

            var isolateIds = new List<ElementId>();
            if (isolateRefs.Count > 0)
            {
                foreach (var raw in isolateRefs)
                {
                    if (string.IsNullOrWhiteSpace(raw)) continue;
                    var trimmed = raw.Trim();
                    Element? found = null;
                    if (long.TryParse(trimmed, out long numId))
                    {
                        found = doc.GetElement(ElementIdCompat.FromInt64(numId));
                    }
                    if (found == null)
                    {
                        found = doc.GetElement(trimmed);
                    }
                    if (found != null)
                    {
                        isolateIds.Add(found.Id);
                    }
                }
            }

            string fullOutPath = Path.GetFullPath(outPath);
            string outDir = Path.GetDirectoryName(fullOutPath) ?? Path.GetTempPath();
            Directory.CreateDirectory(outDir);

            string tempPrefix = $"_rvt_shot_{Guid.NewGuid():N}";
            string tempBasePath = Path.Combine(outDir, tempPrefix);
            bool sectionBoxApplied = false;

            Transaction? tempTx = null;
            try
            {
                if (isolateIds.Count > 0)
                {
                    tempTx = new Transaction(doc, "rvt screenshot temporary isolate");
                    tempTx.Start();
                    targetView.IsolateElementsTemporary(isolateIds);
                    targetView.ConvertTemporaryHideIsolateToPermanent();
                    if (applySectionBox && targetView is View3D view3d)
                    {
                        var unionBox = ComputeUnionBoundingBox(doc, isolateIds, paddingFeet: 2.0);
                        if (unionBox != null)
                        {
                            view3d.IsSectionBoxActive = true;
                            view3d.SetSectionBox(unionBox);
                            sectionBoxApplied = true;
                        }
                    }
                    doc.Regenerate();
                }

                var exportOpts = new ImageExportOptions
                {
                    ZoomType = ZoomFitType.FitToPage,
                    PixelSize = pixelSize,
                    ImageResolution = ImageResolution.DPI_150,
                    FitDirection = FitDirectionType.Horizontal,
                    ExportRange = ExportRange.SetOfViews,
                    HLRandWFViewsFileType = ImageFileType.PNG,
                    ShadowViewsFileType = ImageFileType.PNG,
                    FilePath = tempBasePath
                };
                exportOpts.SetViewsAndSheets(new List<ElementId> { targetView.Id });
                doc.ExportImage(exportOpts);
            }
            finally
            {
                if (tempTx != null)
                {
                    try
                    {
                        if (tempTx.HasStarted() && !tempTx.HasEnded())
                            tempTx.RollBack();
                    }
                    catch { }
                    tempTx.Dispose();
                }
            }

            var exported = Directory.GetFiles(outDir, tempPrefix + "*.png")
                .OrderByDescending(f => new FileInfo(f).LastWriteTimeUtc)
                .ToList();
            if (exported.Count == 0)
            {
                return new HostResponseDto
                {
                    Ok = false,
                    ErrorCode = "internal_error",
                    ErrorMessage = $"Revit ExportImage completed but produced no PNG file for view '{targetView.Name}'."
                };
            }

            string sourcePng = exported[0];
            if (!string.Equals(sourcePng, fullOutPath, StringComparison.OrdinalIgnoreCase))
            {
                if (File.Exists(fullOutPath)) File.Delete(fullOutPath);
                File.Move(sourcePng, fullOutPath);
            }
            for (int i = 1; i < exported.Count; i++)
            {
                try { File.Delete(exported[i]); } catch { }
            }

            long byteLen = new FileInfo(fullOutPath).Length;
            return new HostResponseDto
            {
                Ok = true,
                Result = new Dictionary<string, object?>
                {
                    ["path"] = fullOutPath,
                    ["view_id"] = targetView.Id.ToInt64(),
                    ["view_unique_id"] = targetView.UniqueId,
                    ["view_name"] = targetView.Name,
                    ["view_type"] = targetView.ViewType.ToString(),
                    ["pixel_size"] = pixelSize,
                    ["bytes"] = byteLen,
                    ["isolated_count"] = isolateIds.Count,
                    ["section_box_applied"] = sectionBoxApplied
                }
            };
        }

        private static View? ResolveExportView(UIApplication uiApp, Document doc, string? viewRef, out List<string> availableNames)
        {
            var views = new FilteredElementCollector(doc)
                .OfClass(typeof(View))
                .Cast<View>()
                .Where(v => !v.IsTemplate && v.CanBePrinted && v.ViewType != ViewType.ProjectBrowser && v.ViewType != ViewType.SystemBrowser)
                .OrderBy(v => v.ViewType == ViewType.FloorPlan ? 0 : v.ViewType == ViewType.ThreeD ? 1 : v.ViewType == ViewType.Section ? 2 : v.ViewType == ViewType.Elevation ? 3 : 4)
                .ToList();

            availableNames = views.Select(v => $"{v.Name} ({v.ViewType})").ToList();

            if (string.IsNullOrWhiteSpace(viewRef))
            {
                var active = uiApp.ActiveUIDocument?.Document != null && uiApp.ActiveUIDocument.Document.Equals(doc)
                    ? uiApp.ActiveUIDocument.ActiveView
                    : null;
                if (active != null && !active.IsTemplate && active.CanBePrinted)
                    return active;

                return views.FirstOrDefault(v => v.ViewType == ViewType.FloorPlan)
                    ?? views.FirstOrDefault(v => v.ViewType == ViewType.ThreeD)
                    ?? views.FirstOrDefault();
            }

            string needle = viewRef!.Trim();

            if (long.TryParse(needle, out long numId))
            {
                var byId = views.FirstOrDefault(v => v.Id.ToInt64() == numId);
                if (byId != null) return byId;
            }
            var byUid = views.FirstOrDefault(v => string.Equals(v.UniqueId, needle, StringComparison.OrdinalIgnoreCase));
            if (byUid != null) return byUid;
            var byName = views.FirstOrDefault(v => string.Equals(v.Name, needle, StringComparison.OrdinalIgnoreCase));
            if (byName != null) return byName;
            var byTyped = views.FirstOrDefault(v =>
                string.Equals($"{v.ViewType}: {v.Name}", needle, StringComparison.OrdinalIgnoreCase)
                || string.Equals($"{v.ViewType} - {v.Name}", needle, StringComparison.OrdinalIgnoreCase));
            if (byTyped != null) return byTyped;
            return views.FirstOrDefault(v => v.Name.IndexOf(needle, StringComparison.OrdinalIgnoreCase) >= 0);
        }

        private static BoundingBoxXYZ? ComputeUnionBoundingBox(Document doc, List<ElementId> ids, double paddingFeet)
        {
            double minX = double.MaxValue, minY = double.MaxValue, minZ = double.MaxValue;
            double maxX = double.MinValue, maxY = double.MinValue, maxZ = double.MinValue;
            bool any = false;
            foreach (var id in ids)
            {
                var el = doc.GetElement(id);
                var bb = el?.get_BoundingBox(null);
                if (bb == null) continue;
                any = true;
                minX = Math.Min(minX, bb.Min.X);
                minY = Math.Min(minY, bb.Min.Y);
                minZ = Math.Min(minZ, bb.Min.Z);
                maxX = Math.Max(maxX, bb.Max.X);
                maxY = Math.Max(maxY, bb.Max.Y);
                maxZ = Math.Max(maxZ, bb.Max.Z);
            }
            if (!any) return null;
            return new BoundingBoxXYZ
            {
                Min = new XYZ(minX - paddingFeet, minY - paddingFeet, minZ - paddingFeet),
                Max = new XYZ(maxX + paddingFeet, maxY + paddingFeet, maxZ + paddingFeet)
            };
        }

        private HostResponseDto HandleSaveDocument(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            var previewViewRef = MiniJson.GetString(cmd, "preview_view");
            var doc = ResolveDocument(uiApp, docId);
            if (doc == null)
                return new HostResponseDto { Ok = false, ErrorCode = "document_not_found", ErrorMessage = $"Document '{docId}' not found." };

            string? before = GetDocVersionGuid(doc);
            var result = new Dictionary<string, object?>
            {
                ["saved"] = true,
                ["path"] = doc.PathName
            };

            if (!string.IsNullOrWhiteSpace(previewViewRef))
            {
                var targetView = ResolveExportView(uiApp, doc, previewViewRef, out var avail);
                if (targetView == null)
                {
                    string list = avail.Count > 0 ? string.Join(", ", avail.Take(20)) : "(none)";
                    return new HostResponseDto
                    {
                        Ok = false,
                        ErrorCode = "invalid_request",
                        ErrorMessage = $"Preview view '{previewViewRef}' not found. Available views: {list}"
                    };
                }
                var saveOpts = new SaveOptions { PreviewViewId = targetView.Id };
                doc.Save(saveOpts);
                result["preview_view_id"] = targetView.Id.ToInt64();
                result["preview_view_name"] = targetView.Name;
                result["preview_view_type"] = targetView.ViewType.ToString();
            }
            else
            {
                doc.Save();
            }

            return new HostResponseDto
            {
                Ok = true,
                DocVersionBefore = before,
                DocVersionAfter = GetDocVersionGuid(doc),
                Result = result
            };
        }

        private HostResponseDto HandleSyncDocument(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            var comment = MiniJson.GetString(cmd, "comment") ?? "Synced via rvt-harness";
            bool compact = MiniJson.GetBool(cmd, "compact", false);

            var doc = ResolveDocument(uiApp, docId);
            if (doc == null)
                return new HostResponseDto { Ok = false, ErrorCode = "document_not_found", ErrorMessage = $"Document '{docId}' not found." };

            if (!doc.IsWorkshared)
                return new HostResponseDto { Ok = false, ErrorCode = "invalid_request", ErrorMessage = "Document is not workshared; use save instead." };

            string? before = GetDocVersionGuid(doc);
            var tOpts = new TransactWithCentralOptions();
            var sOpts = new SynchronizeWithCentralOptions
            {
                Comment = comment,
                Compact = compact,
                SaveLocalBefore = true,
                SaveLocalAfter = true
            };
            sOpts.SetRelinquishOptions(new RelinquishOptions(true));
            doc.SynchronizeWithCentral(tOpts, sOpts);

            return new HostResponseDto
            {
                Ok = true,
                DocVersionBefore = before,
                DocVersionAfter = GetDocVersionGuid(doc),
                Result = new Dictionary<string, object?> { ["synced"] = true, ["comment"] = comment }
            };
        }

        private HostResponseDto HandleCloseDocument(UIApplication uiApp, Dictionary<string, object?> cmd)
        {
            var docId = MiniJson.GetString(cmd, "doc_id") ?? string.Empty;
            bool save = MiniJson.GetBool(cmd, "save", false);
            var doc = ResolveDocument(uiApp, docId);
            if (doc == null)
                return new HostResponseDto { Ok = false, ErrorCode = "document_not_found", ErrorMessage = $"Document '{docId}' not found." };

            bool closed = doc.Close(save);
            if (closed) _docLookup.Remove(docId);
            return new HostResponseDto
            {
                Ok = closed,
                ErrorCode = closed ? null : "invalid_request",
                ErrorMessage = closed ? null : "Revit refused to close the document (it may be the active UI document).",
                Result = new Dictionary<string, object?> { ["closed"] = closed }
            };
        }

        private void OnIdling(object? sender, IdlingEventArgs e)
        {
            if (!_loggedFirstIdling)
            {
                _loggedFirstIdling = true;
                Log("Idling fired for the first time");
            }
            if (sender is UIApplication uiApp)
                _uiApp = uiApp;

            var now = DateTime.UtcNow;
            _lastMainThreadTick = now;

            if (!_registered && _uiApp != null && (now - _lastRegisterAttempt).TotalSeconds >= 5.0)
            {
                _lastRegisterAttempt = now;
                ScheduleRegisterWithBroker(SnapshotDocuments(_uiApp));
            }

            if (_uiApp != null)
            {
                SendMainThreadHeartbeat(_uiApp, force: false);
            }

            VerifyUnloadsIfDue();
        }

        private void SendMainThreadHeartbeat(UIApplication uiApp, bool force)
        {
            if (!_registered) return;
            var now = DateTime.UtcNow;
            if (!force && (now - _lastHeartbeat).TotalSeconds < 2.0) return;

            _lastHeartbeat = now;
            var docs = SnapshotDocuments(uiApp);
            string state = !string.IsNullOrEmpty(_blockingDialogTitle)
                ? "blocked"
                : _busy ? "busy" : docs.Count == 0 ? "ready" : "idle";

            var payload = new Dictionary<string, object?>
            {
                ["op"] = "host_heartbeat",
                ["pid"] = Process.GetCurrentProcess().Id,
                ["token"] = _token,
                ["state"] = state,
                ["blocking_dialog"] = _blockingDialogTitle,
                ["documents"] = docs.Select(d => (object?)d.ToMap()).ToList(),
                ["leaked_bytes"] = _scriptEngine.TotalLeakedBytes,
                ["pinned_runs"] = _scriptEngine.PinnedRunCount
            };
            Task.Run(() => HostPipeServer.SendToBroker(_brokerPipe, payload, timeoutMs: 500));
        }

        private void VerifyUnloadsIfDue()
        {
            var now = DateTime.UtcNow;
            if (!_busy && (now - _lastUnloadVerify).TotalSeconds >= 5.0)
            {
                _lastUnloadVerify = now;
                _scriptEngine.VerifyPendingUnloads();
            }
        }

        private void OnDialogBoxShowing(object? sender, DialogBoxShowingEventArgs e)
        {
            string title = e is TaskDialogShowingEventArgs td
                ? (!string.IsNullOrEmpty(td.Message) ? $"{td.DialogId}: {td.Message}" : td.DialogId)
                : e.DialogId;
            _blockingDialogTitle = string.IsNullOrWhiteSpace(title) ? "Modal Dialog" : title;
            Log($"DialogBoxShowing: {_blockingDialogTitle}");

            if (_managed && title.IndexOf("Unresolved References", StringComparison.OrdinalIgnoreCase) >= 0)
            {
                e.OverrideResult((int)TaskDialogResult.CommandLink2);
                _blockingDialogTitle = null;
                return;
            }

            Task.Run(async () =>
            {
                await Task.Delay(500).ConfigureAwait(false);
                _blockingDialogTitle = null;
            });
        }

        private void OnDocumentChanged(object? sender, DocumentChangedEventArgs e)
        {
            try
            {
                var doc = e.GetDocument();
                var txNames = e.GetTransactionNames();
                var txName = txNames != null && txNames.Count > 0 ? string.Join("; ", txNames) : "Transaction";

                var txc = new TransactionChangeDto { Name = txName };
                int remaining = _activeRun != null
                    ? Math.Max(0, ActiveRunCapture.MaxCapturedElementsPerRun - _activeRun.CapturedElementCount)
                    : 2000;

                foreach (var id in e.GetAddedElementIds())
                {
                    if (remaining-- <= 0) break;
                    txc.Added.Add(DescribeElement(doc, id, "added"));
                }
                foreach (var id in e.GetModifiedElementIds())
                {
                    if (remaining-- <= 0) break;
                    txc.Modified.Add(DescribeElement(doc, id, "modified"));
                }
                foreach (var id in e.GetDeletedElementIds())
                {
                    if (remaining-- <= 0) break;
                    txc.Deleted.Add(new ElementChangeDto
                    {
                        UniqueId = $"deleted:{id.ToInt64()}",
                        ElementId = id.ToInt64(),
                        Action = "deleted"
                    });
                }

                if (_activeRun != null)
                {
                    _activeRun.Transactions.Add(txc);
                    _activeRun.CapturedElementCount += txc.Added.Count + txc.Modified.Count + txc.Deleted.Count;
                }
                else
                {
                    var summary = BuildDocumentSummary(doc, isBackground: false, isDetached: false, isReadonly: doc.IsReadOnly);
                    var payload = new Dictionary<string, object?>
                    {
                        ["op"] = "host_report_external_tx",
                        ["pid"] = Process.GetCurrentProcess().Id,
                        ["token"] = _token,
                        ["doc_id"] = summary.Id,
                        ["doc_path"] = summary.Path,
                        ["central_identity"] = summary.Central,
                        ["actor_kind"] = "human",
                        ["windows_user"] = Environment.UserName,
                        ["transactions"] = new List<object?> { txc.ToMap() },
                        ["doc_version_after"] = summary.VersionGuid
                    };
                    Task.Run(() => HostPipeServer.SendToBroker(_brokerPipe, payload, timeoutMs: 1000));
                }
            }
            catch { }
        }

        private void OnDocumentOpening(object? sender, DocumentOpeningEventArgs e)
        {
            try
            {
                if (!e.Cancellable) return;
                string? path = e.PathName;
                if (string.IsNullOrWhiteSpace(path)) return;

                var checkCmd = new Dictionary<string, object?>
                {
                    ["op"] = "host_check_central_open",
                    ["pid"] = Process.GetCurrentProcess().Id,
                    ["token"] = _token,
                    ["central"] = new Dictionary<string, object?>
                    {
                        ["kind"] = "file",
                        ["unc_path"] = path
                    },
                    ["is_detached"] = _openingDetached
                };

                var resp = HostPipeServer.SendToBroker(_brokerPipe, checkCmd, timeoutMs: 1500);
                if (resp != null && !MiniJson.GetBool(resp, "ok", true))
                {
                    var errObj = MiniJson.GetObject(resp, "error");
                    var msg = errObj != null ? MiniJson.GetString(errObj, "message") : "Central model already open in another Revit instance.";
                    Log($"DocumentOpening CANCELLED path={path} reason={msg}");
                    e.Cancel();
                    if (!_managed)
                    {
                        TaskDialog.Show("rvt — Central Model Already Open", msg ?? "Open cancelled to prevent worksharing conflict.");
                    }
                }
            }
            catch { }
        }

        private void OnDocumentOpened(object? sender, DocumentOpenedEventArgs e)
        {
            if (e.Document != null)
            {
                var id = ComputeDocId(e.Document);
                _docLookup[id] = e.Document;
            }
        }

        private void OnDocumentClosed(object? sender, DocumentClosedEventArgs e)
        {
        }

        private void ScheduleRegisterWithBroker(List<DocumentSummaryDto> docs)
        {
            if (_registered) return;
            if (Interlocked.CompareExchange(ref _registerInFlight, 1, 0) != 0) return;
            Task.Run(() =>
            {
                try
                {
                    TryRegisterWithBroker(docs);
                }
                finally
                {
                    Interlocked.Exchange(ref _registerInFlight, 0);
                }
            });
        }

        private void TryRegisterWithBroker(List<DocumentSummaryDto> docs)
        {
            int pid = Process.GetCurrentProcess().Id;
            var cmd = new Dictionary<string, object?>
            {
                ["op"] = "host_register",
                ["instance_id"] = _instanceId,
                ["pid"] = pid,
                ["year"] = _revitYear,
                ["build"] = _revitBuild,
                ["managed"] = _managed,
                ["pipe_name"] = _pipeServer?.FullPipePath ?? $@"\\.\pipe\rvt-host-{pid}",
                ["token"] = _token,
                ["documents"] = docs.Select(d => (object?)d.ToMap()).ToList()
            };
            var resp = HostPipeServer.SendToBroker(_brokerPipe, cmd, timeoutMs: 400);
            if (resp != null && MiniJson.GetBool(resp, "ok", false))
            {
                _registered = true;
                Log($"Registered with broker on {_brokerPipe} (docs={docs.Count})");
            }
        }

        private List<DocumentSummaryDto> SnapshotDocuments(UIApplication uiApp)
        {
            var list = new List<DocumentSummaryDto>();
            var activeDoc = uiApp.ActiveUIDocument?.Document;
            foreach (Document doc in uiApp.Application.Documents)
            {
                if (!doc.IsValidObject || doc.IsLinked) continue;
                var summary = BuildDocumentSummary(doc, isBackground: !ReferenceEquals(doc, activeDoc), isDetached: false, isReadonly: doc.IsReadOnly);
                _docLookup[summary.Id] = doc;
                list.Add(summary);
            }
            return list;
        }

        private Document? ResolveDocument(UIApplication uiApp, string docRef)
        {
            if (string.IsNullOrWhiteSpace(docRef))
                return uiApp.ActiveUIDocument?.Document;

            if (_docLookup.TryGetValue(docRef, out var cached) && cached.IsValidObject)
                return cached;

            foreach (Document d in uiApp.Application.Documents)
            {
                if (!d.IsValidObject || d.IsLinked) continue;
                if (string.Equals(ComputeDocId(d), docRef, StringComparison.OrdinalIgnoreCase)
                    || string.Equals(d.PathName, docRef, StringComparison.OrdinalIgnoreCase)
                    || string.Equals(d.Title, docRef, StringComparison.OrdinalIgnoreCase))
                {
                    return d;
                }
            }
            return null;
        }

        private static DocumentSummaryDto BuildDocumentSummary(Document doc, bool isBackground, bool isDetached, bool isReadonly)
        {
            string? central = null;
            Dictionary<string, object?>? centralId = null;

            if (doc.IsWorkshared)
            {
                try
                {
                    if (doc.IsModelInCloud)
                    {
                        var cmp = doc.GetCloudModelPath();
                        var pGuid = cmp.GetProjectGUID().ToString("D");
                        var mGuid = cmp.GetModelGUID().ToString("D");
                        central = $"cloud:{pGuid}:{mGuid}";
                        centralId = new Dictionary<string, object?>
                        {
                            ["kind"] = "cloud",
                            ["project_guid"] = pGuid,
                            ["model_guid"] = mGuid
                        };
                    }
                    else
                    {
                        var mp = doc.GetWorksharingCentralModelPath();
                        if (mp != null)
                        {
                            central = ModelPathUtils.ConvertModelPathToUserVisiblePath(mp);
                            centralId = new Dictionary<string, object?>
                            {
                                ["kind"] = "file",
                                ["unc_path"] = central
                            };
                        }
                    }
                }
                catch { }
            }

            string? path = string.IsNullOrWhiteSpace(doc.PathName) ? null : doc.PathName;
            return new DocumentSummaryDto
            {
                Id = ComputeDocId(doc),
                Title = doc.Title,
                Path = path,
                NormalizedPath = path?.Replace('/', '\\'),
                Central = central,
                CentralIdentity = centralId,
                IsWorkshared = doc.IsWorkshared,
                IsDetached = isDetached,
                IsReadonly = isReadonly,
                IsBackground = isBackground,
                IsModified = doc.IsModified,
                VersionGuid = GetDocVersionGuid(doc)
            };
        }

        private static string ComputeDocId(Document doc)
        {
            var raw = !string.IsNullOrWhiteSpace(doc.PathName) ? doc.PathName.ToLowerInvariant() : doc.Title;
            using var sha = SHA256.Create();
            var h = sha.ComputeHash(System.Text.Encoding.UTF8.GetBytes(raw));
            return "d_" + BitConverter.ToString(h, 0, 6).Replace("-", "").ToLowerInvariant();
        }

        private static string? GetDocVersionGuid(Document doc)
        {
            try
            {
                var dv = Document.GetDocumentVersion(doc);
                return dv != null ? $"{dv.VersionGUID:D}:{dv.NumberOfSaves}" : null;
            }
            catch
            {
                return null;
            }
        }

        private static ElementChangeDto DescribeElement(Document doc, ElementId id, string action)
        {
            var elem = doc.GetElement(id);
            return new ElementChangeDto
            {
                UniqueId = elem?.UniqueId ?? $"elem:{id.ToInt64()}",
                ElementId = id.ToInt64(),
                Category = elem?.Category?.Name,
                Action = action
            };
        }

        private static bool TryResolveBuiltInCategory(string name, out BuiltInCategory bic)
        {
            bic = BuiltInCategory.INVALID;
            if (string.IsNullOrWhiteSpace(name)) return false;
            if (Enum.TryParse(name, ignoreCase: true, out bic)) return true;
            if (Enum.TryParse("OST_" + name, ignoreCase: true, out bic)) return true;
            return false;
        }

        private static string? ReadParameterString(Parameter p)
        {
            if (!p.HasValue) return null;
            var valStr = p.AsValueString();
            if (!string.IsNullOrEmpty(valStr)) return valStr;
            return p.StorageType switch
            {
                StorageType.String => p.AsString(),
                StorageType.Integer => p.AsInteger().ToString(),
                StorageType.Double => p.AsDouble().ToString("G15"),
                StorageType.ElementId => p.AsElementId().ToInt64().ToString(),
                _ => null
            };
        }

        private static string GenerateRandomToken()
        {
            var buf = new byte[24];
            using var rng = RandomNumberGenerator.Create();
            rng.GetBytes(buf);
            return BitConverter.ToString(buf).Replace("-", "").ToLowerInvariant();
        }

        private static int InferCompiledYear()
        {
#if REVIT2027
            return 2027;
#elif REVIT2026
            return 2026;
#elif REVIT2025
            return 2025;
#elif REVIT2023
            return 2023;
#elif REVIT2022
            return 2022;
#elif REVIT2021
            return 2021;
#elif REVIT2020
            return 2020;
#else
            return 2024;
#endif
        }
    }
}
