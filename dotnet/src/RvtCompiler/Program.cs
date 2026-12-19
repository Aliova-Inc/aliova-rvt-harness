using System;
using System.IO;
using System.Text;
using RvtHarness.Protocol;

namespace RvtHarness.Compiler
{
    internal static class Program
    {
        public static int Main(string[] args)
        {
            Console.InputEncoding = Encoding.UTF8;
            Console.OutputEncoding = Encoding.UTF8;

            var compiler = new RoslynScriptCompiler();

            string? line;
            while ((line = Console.In.ReadLine()) != null)
            {
                if (string.IsNullOrWhiteSpace(line)) continue;
                try
                {
                    var obj = MiniJson.ParseObject(line);
                    var op = MiniJson.GetString(obj, "op");
                    if (op == "ping")
                    {
                        var pong = new System.Collections.Generic.Dictionary<string, object?>
                        {
                            ["ok"] = true,
                            ["pong"] = true,
                            ["pid"] = System.Diagnostics.Process.GetCurrentProcess().Id,
                            ["runtime"] = Environment.Version.ToString()
                        };
                        Console.Out.WriteLine(MiniJson.Stringify(pong));
                        Console.Out.Flush();
                        continue;
                    }
                    if (op == "shutdown")
                    {
                        break;
                    }

                    var req = CompileRequestDto.FromMap(obj);
                    var resp = compiler.Compile(req);
                    Console.Out.WriteLine(MiniJson.Stringify(resp.ToMap()));
                    Console.Out.Flush();
                }
                catch (Exception ex)
                {
                    var err = new CompileResponseDto
                    {
                        Ok = false,
                        Diagnostics =
                        {
                            new CompileDiagnosticDto
                            {
                                Id = "RVTC_PROTOCOL",
                                Severity = "error",
                                Message = ex.Message
                            }
                        }
                    };
                    Console.Out.WriteLine(MiniJson.Stringify(err.ToMap()));
                    Console.Out.Flush();
                }
            }

            return 0;
        }
    }
}
