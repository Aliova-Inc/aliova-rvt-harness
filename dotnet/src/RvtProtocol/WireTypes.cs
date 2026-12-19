using System.Collections.Generic;

namespace RvtHarness.Protocol
{
    public sealed class CompileDiagnosticDto
    {
        public string Id { get; set; } = string.Empty;
        public string Severity { get; set; } = "error";
        public string Message { get; set; } = string.Empty;
        public int Line { get; set; }
        public int Column { get; set; }

        public Dictionary<string, object?> ToMap() => new Dictionary<string, object?>
        {
            ["id"] = Id,
            ["severity"] = Severity,
            ["message"] = Message,
            ["line"] = Line,
            ["column"] = Column
        };
    }

    public sealed class CompileRequestDto
    {
        public string RequestId { get; set; } = string.Empty;
        public string Source { get; set; } = string.Empty;
        public int RevitYear { get; set; } = 2024;
        public string TargetTfm { get; set; } = "net48";
        public string? RevitDir { get; set; }
        public string RuntimeDllPath { get; set; } = string.Empty;
        public bool SnippetMode { get; set; }
        public bool RunAndCollectChecks { get; set; } = true;
        public List<string> SessionAssemblyBytesB64 { get; set; } = new List<string>();

        public static CompileRequestDto FromMap(Dictionary<string, object?> m) => new CompileRequestDto
        {
            RequestId = MiniJson.GetString(m, "request_id") ?? string.Empty,
            Source = MiniJson.GetString(m, "source") ?? string.Empty,
            RevitYear = MiniJson.GetInt(m, "revit_year", 2024),
            TargetTfm = MiniJson.GetString(m, "target_tfm") ?? "net48",
            RevitDir = MiniJson.GetString(m, "revit_dir"),
            RuntimeDllPath = MiniJson.GetString(m, "runtime_dll_path") ?? string.Empty,
            SnippetMode = MiniJson.GetBool(m, "snippet_mode", false),
            RunAndCollectChecks = MiniJson.GetBool(m, "run_and_collect_checks", true),
            SessionAssemblyBytesB64 = MiniJson.GetStringList(m, "session_assembly_bytes_b64")
        };
    }

    public sealed class CompileResponseDto
    {
        public string RequestId { get; set; } = string.Empty;
        public bool Ok { get; set; }
        public string? AssemblyBytesB64 { get; set; }
        public string? ContentHash { get; set; }
        public string? EntryType { get; set; }
        public bool RequiresFallbackLoad { get; set; }
        public List<string> FallbackReasons { get; set; } = new List<string>();
        public List<CompileDiagnosticDto> Diagnostics { get; set; } = new List<CompileDiagnosticDto>();
        public long CompileMs { get; set; }

        public Dictionary<string, object?> ToMap()
        {
            var diags = new List<object?>();
            foreach (var d in Diagnostics) diags.Add(d.ToMap());
            return new Dictionary<string, object?>
            {
                ["request_id"] = RequestId,
                ["ok"] = Ok,
                ["assembly_bytes_b64"] = AssemblyBytesB64,
                ["content_hash"] = ContentHash,
                ["entry_type"] = EntryType,
                ["requires_fallback_load"] = RequiresFallbackLoad,
                ["fallback_reasons"] = FallbackReasons,
                ["diagnostics"] = diags,
                ["compile_ms"] = CompileMs
            };
        }
    }

    public sealed class ParameterDeltaDto
    {
        public string Name { get; set; } = string.Empty;
        public string? Before { get; set; }
        public string? After { get; set; }

        public Dictionary<string, object?> ToMap() => new Dictionary<string, object?>
        {
            ["name"] = Name,
            ["before"] = Before,
            ["after"] = After
        };
    }

    public sealed class ElementChangeDto
    {
        public string UniqueId { get; set; } = string.Empty;
        public long ElementId { get; set; }
        public string? Category { get; set; }
        public string Action { get; set; } = string.Empty;
        public List<ParameterDeltaDto> Parameters { get; set; } = new List<ParameterDeltaDto>();

        public Dictionary<string, object?> ToMap()
        {
            var p = new List<object?>();
            foreach (var x in Parameters) p.Add(x.ToMap());
            return new Dictionary<string, object?>
            {
                ["unique_id"] = UniqueId,
                ["element_id"] = ElementId,
                ["category"] = Category,
                ["action"] = Action,
                ["parameters"] = p
            };
        }
    }

    public sealed class TransactionChangeDto
    {
        public string Name { get; set; } = string.Empty;
        public List<ElementChangeDto> Added { get; set; } = new List<ElementChangeDto>();
        public List<ElementChangeDto> Modified { get; set; } = new List<ElementChangeDto>();
        public List<ElementChangeDto> Deleted { get; set; } = new List<ElementChangeDto>();

        public Dictionary<string, object?> ToMap()
        {
            var a = new List<object?>();
            foreach (var x in Added) a.Add(x.ToMap());
            var m = new List<object?>();
            foreach (var x in Modified) m.Add(x.ToMap());
            var d = new List<object?>();
            foreach (var x in Deleted) d.Add(x.ToMap());
            return new Dictionary<string, object?>
            {
                ["name"] = Name,
                ["added"] = a,
                ["modified"] = m,
                ["deleted"] = d
            };
        }
    }

    public sealed class DocumentSummaryDto
    {
        public string Id { get; set; } = string.Empty;
        public string Title { get; set; } = string.Empty;
        public string? Path { get; set; }
        public string? NormalizedPath { get; set; }
        public string? Central { get; set; }
        public Dictionary<string, object?>? CentralIdentity { get; set; }
        public bool IsWorkshared { get; set; }
        public bool IsDetached { get; set; }
        public bool IsReadonly { get; set; }
        public bool IsBackground { get; set; }
        public bool IsModified { get; set; }
        public string? VersionGuid { get; set; }
        public int PendingAgentRuns { get; set; }
        public int PendingHumanTransactions { get; set; }

        public Dictionary<string, object?> ToMap() => new Dictionary<string, object?>
        {
            ["id"] = Id,
            ["title"] = Title,
            ["path"] = Path,
            ["normalized_path"] = NormalizedPath,
            ["central"] = Central,
            ["central_identity"] = CentralIdentity,
            ["is_workshared"] = IsWorkshared,
            ["is_detached"] = IsDetached,
            ["is_readonly"] = IsReadonly,
            ["is_background"] = IsBackground,
            ["is_modified"] = IsModified,
            ["version_guid"] = VersionGuid,
            ["pending_agent_runs"] = PendingAgentRuns,
            ["pending_human_transactions"] = PendingHumanTransactions
        };
    }

    public sealed class HostResponseDto
    {
        public string RequestId { get; set; } = string.Empty;
        public bool Ok { get; set; }
        public object? Result { get; set; }
        public string? ErrorCode { get; set; }
        public string? ErrorMessage { get; set; }
        public string? DocVersionBefore { get; set; }
        public string? DocVersionAfter { get; set; }
        public List<TransactionChangeDto> Transactions { get; set; } = new List<TransactionChangeDto>();
        public bool Pinned { get; set; }
        public string? PinReason { get; set; }
        public long LeakedBytes { get; set; }
        public List<DocumentSummaryDto> Documents { get; set; } = new List<DocumentSummaryDto>();
        public long DurationMs { get; set; }

        public Dictionary<string, object?> ToMap()
        {
            var txs = new List<object?>();
            foreach (var t in Transactions) txs.Add(t.ToMap());
            var docs = new List<object?>();
            foreach (var d in Documents) docs.Add(d.ToMap());
            return new Dictionary<string, object?>
            {
                ["request_id"] = RequestId,
                ["ok"] = Ok,
                ["result"] = Result,
                ["error_code"] = ErrorCode,
                ["error_message"] = ErrorMessage,
                ["doc_version_before"] = DocVersionBefore,
                ["doc_version_after"] = DocVersionAfter,
                ["transactions"] = txs,
                ["pinned"] = Pinned,
                ["pin_reason"] = PinReason,
                ["leaked_bytes"] = LeakedBytes,
                ["documents"] = docs,
                ["duration_ms"] = DurationMs
            };
        }
    }
}
