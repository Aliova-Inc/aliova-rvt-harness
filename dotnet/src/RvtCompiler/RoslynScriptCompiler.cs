using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using RvtHarness.Protocol;

namespace RvtHarness.Compiler
{
    public sealed class RoslynScriptCompiler
    {
        private const int LastNetFrameworkYear = 2024;

        private readonly ConcurrentDictionary<string, IReadOnlyList<MetadataReference>> _refCache =
            new ConcurrentDictionary<string, IReadOnlyList<MetadataReference>>(StringComparer.OrdinalIgnoreCase);

        private readonly ConcurrentDictionary<string, CompileResponseDto> _compileCache =
            new ConcurrentDictionary<string, CompileResponseDto>(StringComparer.Ordinal);

        public CompileResponseDto Compile(CompileRequestDto req)
        {
            var sw = Stopwatch.StartNew();
            var resp = new CompileResponseDto { RequestId = req.RequestId };

            try
            {
                bool hasRevitRefs = !string.IsNullOrWhiteSpace(req.RevitDir) && Directory.Exists(req.RevitDir);
                bool hasHostDll = false;
                string? hostDllPath = null;
                if (!string.IsNullOrWhiteSpace(req.RuntimeDllPath))
                {
                    var dir = Path.GetDirectoryName(req.RuntimeDllPath);
                    if (!string.IsNullOrEmpty(dir))
                    {
                        var candidate = Path.Combine(dir, "RvtHost.dll");
                        if (File.Exists(candidate))
                        {
                            hasHostDll = true;
                            hostDllPath = candidate;
                        }
                    }
                }

                string effectiveSource = req.SnippetMode
                    ? WrapSnippet(req.Source, hasRevitRefs && hasHostDll)
                    : req.Source;

                string contentHash = ComputeContentHash(req, effectiveSource);
                if (req.SessionAssemblyBytesB64.Count == 0 && _compileCache.TryGetValue(contentHash, out var cached))
                {
                    return new CompileResponseDto
                    {
                        RequestId = req.RequestId,
                        Ok = cached.Ok,
                        AssemblyBytesB64 = cached.AssemblyBytesB64,
                        ContentHash = cached.ContentHash,
                        EntryType = cached.EntryType,
                        RequiresFallbackLoad = cached.RequiresFallbackLoad,
                        FallbackReasons = new List<string>(cached.FallbackReasons),
                        Diagnostics = new List<CompileDiagnosticDto>(cached.Diagnostics),
                        CompileMs = sw.ElapsedMilliseconds
                    };
                }

                var references = new List<MetadataReference>(
                    GetBaseReferences(req.RevitYear, req.TargetTfm, req.RevitDir, req.RuntimeDllPath, hostDllPath));

                foreach (var b64 in req.SessionAssemblyBytesB64)
                {
                    if (string.IsNullOrWhiteSpace(b64)) continue;
                    var bytes = Convert.FromBase64String(b64);
                    references.Add(MetadataReference.CreateFromImage(bytes));
                }

                var parseOptions = new CSharpParseOptions(
                    languageVersion: LanguageVersion.Latest,
                    kind: SourceCodeKind.Regular);

                var syntaxTree = CSharpSyntaxTree.ParseText(effectiveSource, parseOptions, path: "Script.cs");

                var asmName = "RvtScript_" + contentHash.Substring(0, 12);
                var compilationOptions = new CSharpCompilationOptions(
                    OutputKind.DynamicallyLinkedLibrary,
                    optimizationLevel: OptimizationLevel.Release,
                    allowUnsafe: true,
                    deterministic: true,
                    nullableContextOptions: NullableContextOptions.Disable);

                var compilation = CSharpCompilation.Create(
                    assemblyName: asmName,
                    syntaxTrees: new[] { syntaxTree },
                    references: references,
                    options: compilationOptions);

                var guardrailErrors = new List<CompileDiagnosticDto>();
                bool checkRunAndCollect = req.RunAndCollectChecks &&
                    (req.RevitYear <= LastNetFrameworkYear || string.Equals(req.TargetTfm, "net48", StringComparison.OrdinalIgnoreCase));

                if (checkRunAndCollect)
                {
                    AnalyzeRunAndCollectConstraints(
                        compilation,
                        syntaxTree,
                        req.RevitYear,
                        guardrailErrors,
                        resp.FallbackReasons,
                        out bool requiresFallback);
                    resp.RequiresFallbackLoad = requiresFallback;
                }

                string? entryType = FindEntryTypeName(compilation, syntaxTree);

                using var peStream = new MemoryStream();
                var emitResult = compilation.Emit(peStream);

                foreach (var diag in emitResult.Diagnostics)
                {
                    if (diag.Severity == DiagnosticSeverity.Hidden) continue;
                    if (diag.Severity == DiagnosticSeverity.Info) continue;
                    var span = diag.Location.GetLineSpan();
                    resp.Diagnostics.Add(new CompileDiagnosticDto
                    {
                        Id = diag.Id,
                        Severity = diag.Severity == DiagnosticSeverity.Error ? "error" : "warning",
                        Message = diag.GetMessage(),
                        Line = span.IsValid ? span.StartLinePosition.Line + 1 : 0,
                        Column = span.IsValid ? span.StartLinePosition.Character + 1 : 0
                    });
                }

                resp.Diagnostics.AddRange(guardrailErrors);

                bool hasErrors = !emitResult.Success || guardrailErrors.Any(d => d.Severity == "error");
                if (hasErrors)
                {
                    resp.Ok = false;
                    resp.CompileMs = sw.ElapsedMilliseconds;
                    return resp;
                }

                if (string.IsNullOrEmpty(entryType))
                {
                    resp.Ok = false;
                    resp.Diagnostics.Add(new CompileDiagnosticDto
                    {
                        Id = "RVT0001",
                        Severity = "error",
                        Message = "No script entry class found. Define a public class with a Run(RvtContext ctx) method (or use --code snippet mode).",
                        Line = 1,
                        Column = 1
                    });
                    resp.CompileMs = sw.ElapsedMilliseconds;
                    return resp;
                }

                resp.Ok = true;
                resp.AssemblyBytesB64 = Convert.ToBase64String(peStream.ToArray());
                resp.ContentHash = contentHash;
                resp.EntryType = entryType;
                resp.CompileMs = sw.ElapsedMilliseconds;

                if (req.SessionAssemblyBytesB64.Count == 0)
                {
                    _compileCache[contentHash] = resp;
                }
                return resp;
            }
            catch (Exception ex)
            {
                resp.Ok = false;
                resp.Diagnostics.Add(new CompileDiagnosticDto
                {
                    Id = "RVTC_INTERNAL",
                    Severity = "error",
                    Message = ex.Message,
                    Line = 0,
                    Column = 0
                });
                resp.CompileMs = sw.ElapsedMilliseconds;
                return resp;
            }
        }

        private static void AnalyzeRunAndCollectConstraints(
            CSharpCompilation compilation,
            SyntaxTree tree,
            int revitYear,
            List<CompileDiagnosticDto> diagnostics,
            List<string> fallbackReasons,
            out bool requiresFallback)
        {
            requiresFallback = false;
            var model = compilation.GetSemanticModel(tree);
            var root = tree.GetRoot();

            foreach (var fieldDecl in root.DescendantNodes().OfType<FieldDeclarationSyntax>())
            {
                foreach (var variable in fieldDecl.Declaration.Variables)
                {
                    if (model.GetDeclaredSymbol(variable) is IFieldSymbol fieldSym)
                    {
                        foreach (var attr in fieldSym.GetAttributes())
                        {
                            var attrName = attr.AttributeClass?.ToDisplayString();
                            if (attrName == "System.ThreadStaticAttribute")
                            {
                                var span = variable.GetLocation().GetLineSpan();
                                diagnostics.Add(new CompileDiagnosticDto
                                {
                                    Id = "RVT2024_001",
                                    Severity = "error",
                                    Message = $"[ThreadStatic] field '{fieldSym.Name}' is not supported in Revit {revitYear} RunAndCollect assemblies. Use local variables or ctx.SessionState instead.",
                                    Line = span.StartLinePosition.Line + 1,
                                    Column = span.StartLinePosition.Character + 1
                                });
                            }
                            else if (attrName == "System.ContextStaticAttribute")
                            {
                                var span = variable.GetLocation().GetLineSpan();
                                diagnostics.Add(new CompileDiagnosticDto
                                {
                                    Id = "RVT2024_002",
                                    Severity = "error",
                                    Message = $"[ContextStatic] field '{fieldSym.Name}' is not supported in Revit {revitYear} RunAndCollect assemblies.",
                                    Line = span.StartLinePosition.Line + 1,
                                    Column = span.StartLinePosition.Character + 1
                                });
                            }
                        }
                    }
                }
            }

            foreach (var typeDecl in root.DescendantNodes().OfType<TypeDeclarationSyntax>())
            {
                if (model.GetDeclaredSymbol(typeDecl) is INamedTypeSymbol typeSym)
                {
                    var cur = typeSym.BaseType;
                    while (cur != null)
                    {
                        if (cur.ToDisplayString() == "System.ContextBoundObject")
                        {
                            var span = typeDecl.Identifier.GetLocation().GetLineSpan();
                            diagnostics.Add(new CompileDiagnosticDto
                            {
                                Id = "RVT2024_003",
                                Severity = "error",
                                Message = $"Type '{typeSym.Name}' derives from ContextBoundObject, which is not supported in Revit {revitYear} RunAndCollect assemblies.",
                                Line = span.StartLinePosition.Line + 1,
                                Column = span.StartLinePosition.Character + 1
                            });
                            break;
                        }
                        cur = cur.BaseType;
                    }

                    if (typeSym.TypeKind == TypeKind.Interface)
                    {
                        bool isCom = typeSym.GetAttributes().Any(a =>
                        {
                            var n = a.AttributeClass?.ToDisplayString();
                            return n == "System.Runtime.InteropServices.ComImportAttribute"
                                || n == "System.Runtime.InteropServices.InterfaceTypeAttribute";
                        });
                        if (isCom)
                        {
                            requiresFallback = true;
                            var reason = $"COM interface '{typeSym.ToDisplayString()}' requires non-collectible fallback load on Revit {revitYear}.";
                            fallbackReasons.Add(reason);
                            var span = typeDecl.Identifier.GetLocation().GetLineSpan();
                            diagnostics.Add(new CompileDiagnosticDto
                            {
                                Id = "RVT2024_W02",
                                Severity = "warning",
                                Message = reason,
                                Line = span.StartLinePosition.Line + 1,
                                Column = span.StartLinePosition.Character + 1
                            });
                        }
                    }
                }
            }

            foreach (var methodDecl in root.DescendantNodes().OfType<MethodDeclarationSyntax>())
            {
                if (model.GetDeclaredSymbol(methodDecl) is IMethodSymbol methodSym)
                {
                    bool hasDllImport = methodSym.GetAttributes().Any(a =>
                        a.AttributeClass?.ToDisplayString() == "System.Runtime.InteropServices.DllImportAttribute");
                    if (hasDllImport)
                    {
                        requiresFallback = true;
                        var reason = $"[DllImport] method '{methodSym.ContainingType.Name}.{methodSym.Name}' is not allowed in RunAndCollect; will fall back to normal load charged to leak budget.";
                        fallbackReasons.Add(reason);
                        var span = methodDecl.Identifier.GetLocation().GetLineSpan();
                        diagnostics.Add(new CompileDiagnosticDto
                        {
                            Id = "RVT2024_W01",
                            Severity = "warning",
                            Message = reason,
                            Line = span.StartLinePosition.Line + 1,
                            Column = span.StartLinePosition.Character + 1
                        });
                    }
                }
            }
        }

        private static string? FindEntryTypeName(CSharpCompilation compilation, SyntaxTree tree)
        {
            var model = compilation.GetSemanticModel(tree);
            var root = tree.GetRoot();

            foreach (var classDecl in root.DescendantNodes().OfType<ClassDeclarationSyntax>())
            {
                if (model.GetDeclaredSymbol(classDecl) is INamedTypeSymbol sym)
                {
                    if (sym.IsAbstract || sym.TypeParameters.Length > 0) continue;
                    var runMethod = sym.GetMembers("Run")
                        .OfType<IMethodSymbol>()
                        .FirstOrDefault(m => m.DeclaredAccessibility == Accessibility.Public && m.Parameters.Length <= 1);
                    if (runMethod != null)
                    {
                        return GetClrMetadataName(sym);
                    }
                }
            }
            return null;
        }

        private static string GetClrMetadataName(INamedTypeSymbol sym)
        {
            if (sym.ContainingType != null)
            {
                return GetClrMetadataName(sym.ContainingType) + "+" + sym.MetadataName;
            }
            if (sym.ContainingNamespace != null && !sym.ContainingNamespace.IsGlobalNamespace)
            {
                return sym.ContainingNamespace.ToDisplayString() + "." + sym.MetadataName;
            }
            return sym.MetadataName;
        }

        private static string WrapSnippet(string body, bool useRevitContext)
        {
            var sb = new StringBuilder();
            sb.AppendLine("using System;");
            sb.AppendLine("using System.Collections.Generic;");
            sb.AppendLine("using System.Linq;");
            sb.AppendLine("using System.Threading;");
            sb.AppendLine("using System.Threading.Tasks;");
            sb.AppendLine("using RvtHarness.Runtime;");
            if (useRevitContext)
            {
                sb.AppendLine("using Autodesk.Revit.DB;");
                sb.AppendLine("using Autodesk.Revit.UI;");
                sb.AppendLine("using RvtHarness.Host;");
            }
            sb.AppendLine("public sealed class __RvtSnippetScript");
            sb.AppendLine("{");
            string ctxType = useRevitContext ? "RvtContext" : "RvtContextBase";
            bool looksAsync = body.Contains("await ");
            if (looksAsync)
                sb.AppendLine($"    public async Task Run({ctxType} ctx)");
            else
                sb.AppendLine($"    public void Run({ctxType} ctx)");
            sb.AppendLine("    {");
            sb.AppendLine(body);
            sb.AppendLine("    }");
            sb.AppendLine("}");
            return sb.ToString();
        }

        private IReadOnlyList<MetadataReference> GetBaseReferences(
            int revitYear,
            string targetTfm,
            string? revitDir,
            string runtimeDllPath,
            string? hostDllPath)
        {
            string key = $"{revitYear}|{targetTfm}|{revitDir ?? ""}|{runtimeDllPath}|{hostDllPath ?? ""}";
            return _refCache.GetOrAdd(key, _ => BuildReferenceList(revitYear, targetTfm, revitDir, runtimeDllPath, hostDllPath));
        }

        private static IReadOnlyList<MetadataReference> BuildReferenceList(
            int revitYear,
            string targetTfm,
            string? revitDir,
            string runtimeDllPath,
            string? hostDllPath)
        {
            var refs = new List<MetadataReference>();
            var addedNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);

            void TryAdd(string? path)
            {
                if (string.IsNullOrWhiteSpace(path) || !File.Exists(path)) return;
                var fileName = Path.GetFileName(path!);
                if (fileName.EndsWith(".Native.dll", StringComparison.OrdinalIgnoreCase)) return;
                if (!addedNames.Add(fileName)) return;
                try
                {
                    System.Reflection.AssemblyName.GetAssemblyName(path!);
                    refs.Add(MetadataReference.CreateFromFile(path!));
                }
                catch
                {
                }
            }

            string tfm = targetTfm.Trim().ToLowerInvariant();
            if (tfm.StartsWith("net48") || revitYear <= LastNetFrameworkYear && !tfm.StartsWith("net8") && !tfm.StartsWith("net10"))
            {
                string fxDir = @"C:\Windows\Microsoft.NET\Framework64\v4.0.30319";
                string[] coreFx =
                {
                    "mscorlib.dll",
                    "System.dll",
                    "System.Core.dll",
                    "System.Data.dll",
                    "System.Drawing.dll",
                    "System.Numerics.dll",
                    "System.Runtime.Serialization.dll",
                    "System.Windows.Forms.dll",
                    "System.Xml.dll",
                    "System.Xml.Linq.dll",
                    "Microsoft.CSharp.dll",
                    "netstandard.dll"
                };
                foreach (var dll in coreFx)
                    TryAdd(Path.Combine(fxDir, dll));

                string wpfDir = Path.Combine(fxDir, "WPF");
                if (Directory.Exists(wpfDir))
                {
                    TryAdd(Path.Combine(wpfDir, "PresentationCore.dll"));
                    TryAdd(Path.Combine(wpfDir, "PresentationFramework.dll"));
                    TryAdd(Path.Combine(wpfDir, "WindowsBase.dll"));
                }
            }
            else
            {
                int major = tfm.StartsWith("net10") ? 10 : 8;
                string? netCoreDir = FindSharedRuntimeDir("Microsoft.NETCore.App", major);
                if (netCoreDir != null)
                {
                    foreach (var dll in Directory.GetFiles(netCoreDir, "*.dll"))
                    {
                        var name = Path.GetFileName(dll);
                        if (name.StartsWith("System.", StringComparison.OrdinalIgnoreCase)
                            || name.Equals("mscorlib.dll", StringComparison.OrdinalIgnoreCase)
                            || name.Equals("netstandard.dll", StringComparison.OrdinalIgnoreCase)
                            || name.StartsWith("Microsoft.CSharp", StringComparison.OrdinalIgnoreCase))
                        {
                            TryAdd(dll);
                        }
                    }
                }
                string? desktopDir = FindSharedRuntimeDir("Microsoft.WindowsDesktop.App", major);
                if (desktopDir != null)
                {
                    TryAdd(Path.Combine(desktopDir, "PresentationCore.dll"));
                    TryAdd(Path.Combine(desktopDir, "PresentationFramework.dll"));
                    TryAdd(Path.Combine(desktopDir, "WindowsBase.dll"));
                    TryAdd(Path.Combine(desktopDir, "System.Windows.Forms.dll"));
                }
            }

            if (!string.IsNullOrWhiteSpace(revitDir) && Directory.Exists(revitDir))
            {
                TryAdd(Path.Combine(revitDir, "RevitAPI.dll"));
                TryAdd(Path.Combine(revitDir, "RevitAPIUI.dll"));
                TryAdd(Path.Combine(revitDir, "AdWindows.dll"));
                TryAdd(Path.Combine(revitDir, "UIFramework.dll"));
            }

            TryAdd(runtimeDllPath);
            if (!string.IsNullOrEmpty(hostDllPath))
                TryAdd(hostDllPath);

            return refs;
        }

        private static string? FindSharedRuntimeDir(string packName, int major)
        {
            string root = Path.Combine(@"C:\Program Files\dotnet\shared", packName);
            if (!Directory.Exists(root)) return null;
            string prefix = major + ".";
            var candidates = Directory.GetDirectories(root)
                .Select(d => new { Path = d, Name = Path.GetFileName(d) })
                .Where(x => x.Name.StartsWith(prefix, StringComparison.Ordinal))
                .OrderByDescending(x => ParseVersionSafe(x.Name))
                .ToList();
            return candidates.FirstOrDefault()?.Path;
        }

        private static Version ParseVersionSafe(string name)
        {
            var dash = name.IndexOf('-');
            var clean = dash >= 0 ? name.Substring(0, dash) : name;
            return Version.TryParse(clean, out var v) ? v : new Version(0, 0);
        }

        private static string ComputeContentHash(CompileRequestDto req, string effectiveSource)
        {
            using var sha = SHA256.Create();
            string payload = $"{req.RevitYear}|{req.TargetTfm}|{req.RevitDir ?? ""}|{req.RuntimeDllPath}|{req.RunAndCollectChecks}|{effectiveSource}";
            var hash = sha.ComputeHash(Encoding.UTF8.GetBytes(payload));
            var sb = new StringBuilder(hash.Length * 2);
            foreach (var b in hash) sb.Append(b.ToString("x2"));
            return sb.ToString();
        }
    }
}
