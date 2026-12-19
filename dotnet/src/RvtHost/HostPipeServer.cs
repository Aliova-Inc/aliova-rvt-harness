using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Pipes;
using System.Security.AccessControl;
using System.Security.Principal;
using System.Text;
using System.Threading;
using System.Threading.Tasks;
using RvtHarness.Protocol;

namespace RvtHarness.Host
{
    internal sealed class HostPipeServer : IDisposable
    {
        private readonly string _pipeShortName;
        private readonly string _token;
        private readonly Func<Dictionary<string, object?>, Task<HostResponseDto>> _handler;
        private readonly CancellationTokenSource _cts = new CancellationTokenSource();
        private Task? _listenTask;

        public string FullPipePath => @"\\.\pipe\" + _pipeShortName;

        public HostPipeServer(
            int pid,
            string token,
            Func<Dictionary<string, object?>, Task<HostResponseDto>> handler)
        {
            _pipeShortName = $"rvt-host-{pid}";
            _token = token;
            _handler = handler;
        }

        public void Start()
        {
            _listenTask = Task.Run(ListenLoopAsync);
        }

        private async Task ListenLoopAsync()
        {
            while (!_cts.IsCancellationRequested)
            {
                NamedPipeServerStream? pipe = null;
                try
                {
                    pipe = CreateSecurePipeServer(_pipeShortName);
                    await pipe.WaitForConnectionAsync(_cts.Token).ConfigureAwait(false);
                    var accepted = pipe;
                    pipe = null;
                    _ = Task.Run(() => HandleClientAsync(accepted));
                }
                catch (OperationCanceledException)
                {
                    pipe?.Dispose();
                    break;
                }
                catch
                {
                    pipe?.Dispose();
                    await Task.Delay(100).ConfigureAwait(false);
                }
            }
        }

        private async Task HandleClientAsync(NamedPipeServerStream pipe)
        {
            using (pipe)
            using (var reader = new StreamReader(pipe, new UTF8Encoding(false), false, 4096, leaveOpen: true))
            using (var writer = new StreamWriter(pipe, new UTF8Encoding(false), 4096, leaveOpen: true) { AutoFlush = true })
            {
                try
                {
                    string? line;
                    while (!_cts.IsCancellationRequested && (line = await reader.ReadLineAsync().ConfigureAwait(false)) != null)
                    {
                        if (string.IsNullOrWhiteSpace(line)) continue;
                        HostResponseDto resp;
                        try
                        {
                            var req = MiniJson.ParseObject(line);
                            var reqId = MiniJson.GetString(req, "request_id") ?? string.Empty;
                            var reqToken = MiniJson.GetString(req, "token") ?? string.Empty;
                            if (!FixedTimeEquals(reqToken, _token))
                            {
                                resp = new HostResponseDto
                                {
                                    RequestId = reqId,
                                    Ok = false,
                                    ErrorCode = "invalid_request",
                                    ErrorMessage = "Unauthorized: invalid host token."
                                };
                            }
                            else
                            {
                                resp = await _handler(req).ConfigureAwait(false);
                                resp.RequestId = reqId;
                            }
                        }
                        catch (Exception ex)
                        {
                            resp = new HostResponseDto
                            {
                                Ok = false,
                                ErrorCode = "internal_error",
                                ErrorMessage = ex.Message
                            };
                        }

                        await writer.WriteLineAsync(MiniJson.Stringify(resp.ToMap())).ConfigureAwait(false);
                    }
                }
                catch
                {
                }
            }
        }

        private static NamedPipeServerStream CreateSecurePipeServer(string pipeName)
        {
#if NET8_0_OR_GREATER
            return new NamedPipeServerStream(
                pipeName,
                PipeDirection.InOut,
                NamedPipeServerStream.MaxAllowedServerInstances,
                PipeTransmissionMode.Byte,
                PipeOptions.Asynchronous | PipeOptions.CurrentUserOnly);
#else
            var ps = new PipeSecurity();
            var userSid = WindowsIdentity.GetCurrent().User;
            if (userSid != null)
            {
                ps.AddAccessRule(new PipeAccessRule(userSid, PipeAccessRights.FullControl, AccessControlType.Allow));
            }
            ps.AddAccessRule(new PipeAccessRule(
                new SecurityIdentifier(WellKnownSidType.NetworkSid, null),
                PipeAccessRights.FullControl,
                AccessControlType.Deny));

            return new NamedPipeServerStream(
                pipeName,
                PipeDirection.InOut,
                NamedPipeServerStream.MaxAllowedServerInstances,
                PipeTransmissionMode.Byte,
                PipeOptions.Asynchronous,
                65536,
                65536,
                ps);
#endif
        }

        private static bool FixedTimeEquals(string a, string b)
        {
            if (a.Length != b.Length) return false;
            int diff = 0;
            for (int i = 0; i < a.Length; i++) diff |= a[i] ^ b[i];
            return diff == 0;
        }

        public static Dictionary<string, object?>? SendToBroker(
            string brokerPipeName,
            Dictionary<string, object?> command,
            int timeoutMs = 2500)
        {
            try
            {
                string shortName = brokerPipeName;
                const string prefix = @"\\.\pipe\";
                if (shortName.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
                    shortName = shortName.Substring(prefix.Length);

                using var client = new NamedPipeClientStream(".", shortName, PipeDirection.InOut, PipeOptions.None);
                client.Connect(timeoutMs);

                var envelope = new Dictionary<string, object?>
                {
                    ["request_id"] = Guid.NewGuid().ToString("N"),
                    ["caller"] = new Dictionary<string, object?>
                    {
                        ["session_id"] = null,
                        ["agent_label"] = "rvt-host",
                        ["caller_pid"] = System.Diagnostics.Process.GetCurrentProcess().Id,
                        ["parent_pid"] = null,
                        ["process_chain"] = new List<string> { "Revit.exe" },
                        ["windows_user"] = Environment.UserName,
                        ["machine_name"] = Environment.MachineName
                    },
                    ["command"] = command
                };

                using var writer = new StreamWriter(client, new UTF8Encoding(false), 4096, leaveOpen: true) { AutoFlush = true };
                using var reader = new StreamReader(client, new UTF8Encoding(false), false, 4096, leaveOpen: true);
                writer.WriteLine(MiniJson.Stringify(envelope));
                var line = reader.ReadLine();
                return string.IsNullOrWhiteSpace(line) ? null : MiniJson.ParseObject(line!);
            }
            catch
            {
                return null;
            }
        }

        public void Dispose()
        {
            _cts.Cancel();
            _cts.Dispose();
        }
    }
}
