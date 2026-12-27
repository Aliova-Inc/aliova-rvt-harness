# rvt — Revit Agent Harness

MIT-licensed Rust + C# agent harness for driving Autodesk Revit 2024–2027 (2020–2023 experimental) on Windows: multi-agent locking and FIFO leases, central-model conflict protection, memory pressure and admission control, dialog watchdog, unloadable C# script execution (`RunAndCollect` IL rebuilding on Revit 2020–2024 / .NET Framework 4.8 and collectible `AssemblyLoadContext` on Revit 2025–2027 / .NET 8–10), and a tamper-evident SHA-256 SQLite blame ledger.

See [skill/SKILL.md](skill/SKILL.md) for the agent CLI usage guide.

## Prebuilt Releases

Signed Windows x64 `rvt.exe` binaries (with `SKILL.md` and `rvt.exe.sha256`) are published on the [Releases](https://github.com/Aliova-Inc/aliova-rvt-harness/releases) page. Each official release is compiled from the exact source snapshot tagged here and Authenticode-signed by Conseils Aliova Inc. (required for silent `/runhidden` loading and Windows Smart App Control).

## Build from Source

Prerequisites on Windows x64:
- Rust (stable toolchain)
- .NET 8 and .NET 10 SDKs
- Autodesk Revit 2020–2027 (required at runtime, not to compile)

Revit 2020–2023 support is experimental: the add-in and scripts compile against those API versions but have not been verified on live installs. Try it on a copy of a model first.

Build an unsigned self-contained `rvt.exe` bundle:

```powershell
.\scripts\build-release.ps1
```

Outputs are written to `dist\skill\rvt.exe` and `dist\skill\SKILL.md`.

## Install & Verify

```powershell
.\dist\skill\rvt.exe install --autostart
.\dist\skill\rvt.exe doctor
```

Isolation environment overrides:
- `RVT_HOME`: override state directory (default `%LOCALAPPDATA%\rvt`)
- `RVT_BROKER_PIPE`: override broker named pipe (default `\\.\pipe\rvt-broker-v1`)
- `RVT_ADDINS_ROOT`: override Revit Addins directory
- `RVT_SKIP_REGISTRY=1`: skip writing HKCU CodeSigning registry entries during `rvt install`
- `RVT_SKIP_CERT_TRUST=1`: skip registering `RvtHost.dll`'s Authenticode cert in `CurrentUser\TrustedPublisher`

## License

MIT — Copyright (c) 2026 Conseils Aliova Inc. See [LICENSE](LICENSE).
