using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Threading;

namespace RvtHarness.Runtime
{
    public class RvtScope : IDisposable
    {
        private readonly object _gate = new object();
        private readonly List<(string Label, Action Undo)> _cleanups = new List<(string, Action)>();
        private bool _disposed;

        public int ActiveCount
        {
            get { lock (_gate) return _cleanups.Count; }
        }

        public void OnDispose(Action undo, string label = "cleanup")
        {
            if (undo == null) throw new ArgumentNullException(nameof(undo));
            lock (_gate)
            {
                if (_disposed)
                {
                    undo();
                    return;
                }
                _cleanups.Add((label, undo));
            }
        }

        public T Register<T>(T disposable, string? label = null) where T : IDisposable
        {
            if (disposable == null) throw new ArgumentNullException(nameof(disposable));
            OnDispose(() => disposable.Dispose(), label ?? typeof(T).Name);
            return disposable;
        }

        public void Subscribe<TEventArgs>(
            Action<EventHandler<TEventArgs>> add,
            Action<EventHandler<TEventArgs>> remove,
            EventHandler<TEventArgs> handler,
            string label = "event")
        {
            if (add == null) throw new ArgumentNullException(nameof(add));
            if (remove == null) throw new ArgumentNullException(nameof(remove));
            if (handler == null) throw new ArgumentNullException(nameof(handler));
            add(handler);
            OnDispose(() => remove(handler), label);
        }

        public void Subscribe(Action add, Action remove, string label = "event")
        {
            if (add == null) throw new ArgumentNullException(nameof(add));
            if (remove == null) throw new ArgumentNullException(nameof(remove));
            add();
            OnDispose(remove, label);
        }

        public Timer Timer(Action callback, TimeSpan dueTime, TimeSpan period, string label = "timer")
        {
            if (callback == null) throw new ArgumentNullException(nameof(callback));
            var timer = new Timer(_ => callback(), null, dueTime, period);
            OnDispose(() => timer.Dispose(), label);
            return timer;
        }

        public List<string> DisposeAndReportErrors()
        {
            List<(string Label, Action Undo)> items;
            lock (_gate)
            {
                if (_disposed) return new List<string>();
                _disposed = true;
                items = new List<(string, Action)>(_cleanups);
                _cleanups.Clear();
            }

            var errors = new List<string>();
            for (int i = items.Count - 1; i >= 0; i--)
            {
                try
                {
                    items[i].Undo();
                }
                catch (Exception ex)
                {
                    errors.Add($"{items[i].Label}: {ex.Message}");
                }
            }
            return errors;
        }

        public void Dispose()
        {
            DisposeAndReportErrors();
        }
    }

    public class RvtContextBase
    {
        public object? UIApplicationObject { get; set; }
        public object? ApplicationObject { get; set; }
        public object? DocumentObject { get; set; }

        public string RunId { get; set; } = string.Empty;
        public string SessionId { get; set; } = string.Empty;
        public string AgentLabel { get; set; } = string.Empty;
        public string? LeaseId { get; set; }
        public string? LeaseMode { get; set; }

        public RvtScope Scope { get; set; } = new RvtScope();
        public Dictionary<string, object?> Args { get; set; } = new Dictionary<string, object?>(StringComparer.Ordinal);
        public Dictionary<string, object?> Output { get; } = new Dictionary<string, object?>(StringComparer.Ordinal);
        public ConcurrentDictionary<string, object?> SessionState { get; set; } =
            new ConcurrentDictionary<string, object?>(StringComparer.Ordinal);
        public CancellationToken CancellationToken { get; set; }

        private readonly List<string> _logs = new List<string>();
        public IReadOnlyList<string> Logs => _logs;

        public void Log(string message)
        {
            if (message != null) _logs.Add(message);
        }
    }
}
