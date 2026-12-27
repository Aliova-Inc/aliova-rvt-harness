using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Linq;
using System.Reflection;
using System.Runtime.CompilerServices;
using System.Threading.Tasks;
#if NET8_0_OR_GREATER
using System.IO;
using System.Runtime.Loader;
#endif

namespace RvtHarness.Runtime
{
    public sealed class UnloadCheckRecord
    {
        public string RunId { get; set; } = string.Empty;
        public string SessionId { get; set; } = string.Empty;
        public WeakReference Target { get; set; } = null!;
        public long EstimatedBytes { get; set; }
        public int ChecksAttempted { get; set; }
        public string? Hint { get; set; }
    }

    public sealed class UnloadVerificationResult
    {
        public bool VerifiedUnloaded { get; set; }
        public bool Pinned { get; set; }
        public string? PinReason { get; set; }
        public long LeakedBytes { get; set; }
        public int PendingCount { get; set; }
    }

    public sealed class ScriptExecutionResult
    {
        public bool Ok { get; set; }
        public object? ReturnValue { get; set; }
        public Dictionary<string, object?> Output { get; set; } = new Dictionary<string, object?>();
        public List<string> Logs { get; set; } = new List<string>();
        public string? ErrorMessage { get; set; }
        public string? StackTrace { get; set; }
        public bool CacheHit { get; set; }
        public bool UsedFallbackLoad { get; set; }
        public bool Pinned { get; set; }
        public string? PinReason { get; set; }
        public long LeakedBytes { get; set; }
        public List<string> ScopeCleanupErrors { get; set; } = new List<string>();
    }

#if NET8_0_OR_GREATER
    internal sealed class CollectibleScriptAlc : AssemblyLoadContext
    {
        public CollectibleScriptAlc(string name) : base(name, isCollectible: true)
        {
        }

        public Assembly LoadScriptBytes(byte[] peBytes)
        {
            using var ms = new MemoryStream(peBytes);
            return LoadFromStream(ms);
        }

        protected override Assembly? Load(AssemblyName assemblyName)
        {
            foreach (var loaded in Assemblies)
            {
                if (string.Equals(loaded.GetName().Name, assemblyName.Name, StringComparison.OrdinalIgnoreCase))
                    return loaded;
            }

            foreach (var loaded in Default.Assemblies)
            {
                if (string.Equals(loaded.GetName().Name, assemblyName.Name, StringComparison.OrdinalIgnoreCase))
                    return loaded;
            }
            return null;
        }
    }
#endif

    internal sealed class SessionSlot
    {
        public string SessionId { get; }
        public bool Ephemeral { get; }
        public ConcurrentDictionary<string, object?> SessionState { get; } =
            new ConcurrentDictionary<string, object?>(StringComparer.Ordinal);
        public Dictionary<string, (Assembly Asm, Type EntryType)> ScriptCache { get; } =
            new Dictionary<string, (Assembly, Type)>(StringComparer.Ordinal);
        public List<Assembly> LoadedAssemblies { get; } = new List<Assembly>();
        public List<Type> LoadedEntryTypes { get; } = new List<Type>();
        public List<byte[]> SessionPeBytes { get; } = new List<byte[]>();
        public long TotalEstimatedBytes { get; set; }

#if NET8_0_OR_GREATER
        public CollectibleScriptAlc? Alc { get; set; }
#endif

        public SessionSlot(string sessionId, bool ephemeral)
        {
            SessionId = sessionId;
            Ephemeral = ephemeral;
#if NET8_0_OR_GREATER
            Alc = new CollectibleScriptAlc($"rvt_sess_{sessionId}");
#endif
        }
    }

    public sealed class ScriptLoadEngine
    {
        private readonly object _gate = new object();
        private readonly Dictionary<string, SessionSlot> _sessions = new Dictionary<string, SessionSlot>(StringComparer.Ordinal);
        private readonly List<UnloadCheckRecord> _pendingUnloadChecks = new List<UnloadCheckRecord>();

        public long TotalLeakedBytes { get; private set; }
        public int PinnedRunCount { get; private set; }

        public ScriptExecutionResult Execute(
            string runId,
            string? sessionId,
            string contentHash,
            byte[] peBytes,
            string entryTypeName,
            RvtContextBase context,
            bool requiresFallbackLoad = false,
            bool verifyEphemeralUnloadImmediately = false)
        {
            bool ephemeral = string.IsNullOrWhiteSpace(sessionId);
            string effectiveSessionId = ephemeral ? $"__ephemeral_{runId}" : sessionId!;

            var res = new ScriptExecutionResult();
            WeakReference? ephemeralWeakRef = null;
            long estimatedBytes = peBytes.Length;

            try
            {
                ExecuteCore(
                    runId,
                    effectiveSessionId,
                    ephemeral,
                    contentHash,
                    peBytes,
                    entryTypeName,
                    context,
                    requiresFallbackLoad,
                    res,
                    out ephemeralWeakRef);
            }
            catch (Exception ex)
            {
                var unwrapped = ex is TargetInvocationException tie && tie.InnerException != null
                    ? tie.InnerException
                    : ex;
                res.Ok = false;
                res.ErrorMessage = unwrapped.Message;
                res.StackTrace = unwrapped.StackTrace;
            }
            finally
            {
                res.ScopeCleanupErrors = context.Scope.DisposeAndReportErrors();
                res.Output = new Dictionary<string, object?>(context.Output, StringComparer.Ordinal);
                res.Logs = new List<string>(context.Logs);
            }

            if (ephemeral && ephemeralWeakRef != null && !res.UsedFallbackLoad)
            {
                if (verifyEphemeralUnloadImmediately)
                {
                    bool unloaded = ForceGcAndCheckUnloaded(ephemeralWeakRef, maxAttempts: 6);
                    if (!unloaded)
                    {
                        res.Pinned = true;
                        res.PinReason = "Collectible script assembly remained reachable after GC (check event handlers, static fields, or timers outside ctx.Scope).";
                        res.LeakedBytes = estimatedBytes;
                        lock (_gate)
                        {
                            TotalLeakedBytes += estimatedBytes;
                            PinnedRunCount++;
                        }
                    }
                }
                else
                {
                    lock (_gate)
                    {
                        _pendingUnloadChecks.Add(new UnloadCheckRecord
                        {
                            RunId = runId,
                            SessionId = effectiveSessionId,
                            Target = ephemeralWeakRef,
                            EstimatedBytes = estimatedBytes
                        });
                    }
                }
            }

            return res;
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private void ExecuteCore(
            string runId,
            string sessionId,
            bool ephemeral,
            string contentHash,
            byte[] peBytes,
            string entryTypeName,
            RvtContextBase context,
            bool requiresFallbackLoad,
            ScriptExecutionResult res,
            out WeakReference? ephemeralWeakRef)
        {
            ephemeralWeakRef = null;
            SessionSlot slot;
            lock (_gate)
            {
                if (!_sessions.TryGetValue(sessionId, out slot!))
                {
                    slot = new SessionSlot(sessionId, ephemeral);
                    _sessions[sessionId] = slot;
                }
            }

            context.SessionId = sessionId;
            context.SessionState = slot.SessionState;

            Assembly asm;
            Type entryType;

            lock (_gate)
            {
                if (slot.ScriptCache.TryGetValue(contentHash, out var cached))
                {
                    asm = cached.Asm;
                    entryType = cached.EntryType;
                    res.CacheHit = true;
                }
                else
                {
                    asm = LoadAssemblyIntoSlot(slot, peBytes, requiresFallbackLoad, out bool usedFallback);
                    res.UsedFallbackLoad = usedFallback;
                    if (usedFallback)
                    {
                        res.Pinned = true;
                        res.PinReason = "Loaded via non-collectible Assembly.Load fallback (DllImport or COM interface on .NET Framework Revit).";
                        res.LeakedBytes = peBytes.Length;
                        TotalLeakedBytes += peBytes.Length;
                        PinnedRunCount++;
                    }

                    entryType = ResolveEntryType(asm, entryTypeName);
                    slot.ScriptCache[contentHash] = (asm, entryType);
                    slot.LoadedAssemblies.Add(asm);
                    slot.LoadedEntryTypes.Add(entryType);
                    slot.SessionPeBytes.Add(peBytes);
                    slot.TotalEstimatedBytes += peBytes.Length;
                }
            }

            InvokeEntry(entryType, context, res);

            if (ephemeral)
            {
                ephemeralWeakRef = UnloadSlotInternal(sessionId);
            }
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private static void InvokeEntry(Type entryType, RvtContextBase context, ScriptExecutionResult res)
        {
            var runMethod = entryType
                .GetMethods(BindingFlags.Public | BindingFlags.Instance | BindingFlags.Static)
                .FirstOrDefault(m =>
                {
                    if (m.Name != "Run") return false;
                    var ps = m.GetParameters();
                    if (ps.Length == 0) return true;
                    if (ps.Length == 1 && ps[0].ParameterType.IsAssignableFrom(context.GetType())) return true;
                    return false;
                });

            if (runMethod == null)
                throw new MissingMethodException(entryType.FullName, "Run(RvtContext)");

            object? instance = runMethod.IsStatic ? null : Activator.CreateInstance(entryType);
            object?[] invokeArgs = runMethod.GetParameters().Length == 0
                ? Array.Empty<object?>()
                : new object?[] { context };

            var prevSync = System.Threading.SynchronizationContext.Current;
            var pump = new SingleThreadPumpSyncContext();
            System.Threading.SynchronizationContext.SetSynchronizationContext(pump);
            object? ret;
            try
            {
                ret = runMethod.Invoke(instance, invokeArgs);
                if (ret is Task task)
                {
                    pump.RunUntilComplete(task);
                    task.GetAwaiter().GetResult();
                    var taskType = task.GetType();
                    if (taskType.IsGenericType)
                    {
                        var prop = taskType.GetProperty("Result");
                        ret = prop?.GetValue(task);
                    }
                    else
                    {
                        ret = null;
                    }
                }
            }
            finally
            {
                System.Threading.SynchronizationContext.SetSynchronizationContext(prevSync);
                pump.Dispose();
            }

            res.ReturnValue = ret;
            res.Ok = true;
        }

        private sealed class SingleThreadPumpSyncContext : System.Threading.SynchronizationContext, IDisposable
        {
            private readonly BlockingCollection<(System.Threading.SendOrPostCallback Callback, object? State)> _queue =
                new BlockingCollection<(System.Threading.SendOrPostCallback, object?)>();

            public override void Post(System.Threading.SendOrPostCallback d, object? state)
            {
                try { _queue.Add((d, state)); }
                catch (InvalidOperationException) { }
            }

            public override void Send(System.Threading.SendOrPostCallback d, object? state) => d(state);

            public void RunUntilComplete(Task task)
            {
                if (task.IsCompleted) return;
                task.ContinueWith(_ => _queue.CompleteAdding(), TaskScheduler.Default);
                foreach (var item in _queue.GetConsumingEnumerable())
                {
                    item.Callback(item.State);
                }
            }

            public void Dispose() => _queue.Dispose();
        }

        private static Assembly LoadAssemblyIntoSlot(
            SessionSlot slot,
            byte[] peBytes,
            bool requiresFallbackLoad,
            out bool usedFallback)
        {
            usedFallback = false;
#if NET8_0_OR_GREATER
            return slot.Alc!.LoadScriptBytes(peBytes);
#else
            if (requiresFallbackLoad)
            {
                usedFallback = true;
                return Assembly.Load(peBytes);
            }
            return RunAndCollectRebuilder.Rebuild(peBytes, slot.LoadedAssemblies);
#endif
        }

        private static Type ResolveEntryType(Assembly asm, string entryTypeName)
        {
            var t = asm.GetType(entryTypeName, throwOnError: false, ignoreCase: false);
            if (t != null) return t;
            foreach (var candidate in asm.GetTypes())
            {
                if (candidate.FullName == entryTypeName || candidate.Name == entryTypeName)
                    return candidate;
            }
            throw new TypeLoadException($"Entry type '{entryTypeName}' not found in compiled script assembly.");
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        public WeakReference? EndSession(string sessionId, bool verifyImmediately = false)
        {
            var weakRef = UnloadSlotInternal(sessionId);
            if (weakRef == null) return null;

            if (verifyImmediately)
            {
                ForceGcAndCheckUnloaded(weakRef, maxAttempts: 6);
            }
            else
            {
                lock (_gate)
                {
                    _pendingUnloadChecks.Add(new UnloadCheckRecord
                    {
                        RunId = $"session_end:{sessionId}",
                        SessionId = sessionId,
                        Target = weakRef,
                        EstimatedBytes = 65536
                    });
                }
            }
            return weakRef;
        }

        [MethodImpl(MethodImplOptions.NoInlining)]
        private WeakReference? UnloadSlotInternal(string sessionId)
        {
            SessionSlot? slot;
            lock (_gate)
            {
                if (!_sessions.TryGetValue(sessionId, out slot))
                    return null;
                _sessions.Remove(sessionId);
            }

            WeakReference? weakRef = null;
#if NET8_0_OR_GREATER
            if (slot.Alc != null)
            {
                weakRef = new WeakReference(slot.Alc, trackResurrection: true);
                slot.ScriptCache.Clear();
                slot.LoadedAssemblies.Clear();
                slot.SessionState.Clear();
                slot.Alc.Unload();
                slot.Alc = null;
            }
#else
            if (slot.LoadedEntryTypes.Count > 0)
            {
                weakRef = new WeakReference(slot.LoadedEntryTypes[slot.LoadedEntryTypes.Count - 1], trackResurrection: true);
            }
            slot.ScriptCache.Clear();
            slot.LoadedAssemblies.Clear();
            slot.LoadedEntryTypes.Clear();
            slot.SessionState.Clear();
#endif
            return weakRef;
        }

        public IReadOnlyList<byte[]> GetSessionPeBytes(string sessionId)
        {
            lock (_gate)
            {
                if (_sessions.TryGetValue(sessionId, out var slot))
                    return new List<byte[]>(slot.SessionPeBytes);
                return Array.Empty<byte[]>();
            }
        }

        public UnloadVerificationResult VerifyPendingUnloads(int maxAttemptsBeforePin = 3)
        {
            List<UnloadCheckRecord> snapshot;
            lock (_gate)
            {
                if (_pendingUnloadChecks.Count == 0)
                    return new UnloadVerificationResult { VerifiedUnloaded = true, PendingCount = 0 };
                snapshot = new List<UnloadCheckRecord>(_pendingUnloadChecks);
            }

            GC.Collect();
            GC.WaitForPendingFinalizers();
            GC.Collect();

            var result = new UnloadVerificationResult { VerifiedUnloaded = true };
            lock (_gate)
            {
                foreach (var rec in snapshot)
                {
                    if (!rec.Target.IsAlive)
                    {
                        _pendingUnloadChecks.Remove(rec);
                        continue;
                    }
                    rec.ChecksAttempted++;
                    if (rec.ChecksAttempted >= maxAttemptsBeforePin)
                    {
                        _pendingUnloadChecks.Remove(rec);
                        TotalLeakedBytes += rec.EstimatedBytes;
                        PinnedRunCount++;
                        result.VerifiedUnloaded = false;
                        result.Pinned = true;
                        result.LeakedBytes += rec.EstimatedBytes;
                        result.PinReason = $"Run {rec.RunId} remained pinned after {rec.ChecksAttempted} GC cycles.";
                    }
                }
                result.PendingCount = _pendingUnloadChecks.Count;
            }
            return result;
        }

        public static bool ForceGcAndCheckUnloaded(WeakReference weakRef, int maxAttempts = 10)
        {
            for (int i = 0; i < maxAttempts; i++)
            {
                if (!weakRef.IsAlive) return true;
                if (i >= 2) System.Threading.Thread.Sleep(15);
                GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, blocking: true, compacting: true);
                GC.WaitForPendingFinalizers();
                GC.Collect(GC.MaxGeneration, GCCollectionMode.Forced, blocking: true, compacting: true);
            }
            return !weakRef.IsAlive;
        }
    }
}
