pub mod authenticode;
pub mod overlay;
pub use authenticode::{
    ensure_trusted_publisher_from_file, inspect_authenticode_signature, AuthenticodeInfo,
    TrustPublisherOutcome,
};
pub use overlay::{
    compute_pill_coords, render_pill_preview_png, OverlayAction, OverlayHandle, OverlaySnapshot,
};

use anyhow::{anyhow, Context, Result};
use rvt_protocol::{
    addin_id_for_year, default_tfm_for_year, is_experimental_year, uses_net_framework,
    DialogObservation, InstanceMetrics, MachineSnapshot, PressureLevel, RevitInstall,
    SUPPORTED_YEARS,
};
use std::collections::HashMap;
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, BOOL, HLOCAL, HWND, LPARAM, MAX_PATH, RECT,
    STILL_ACTIVE, WPARAM,
};
use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetCurrentThreadId, GetExitCodeProcess, GetGuiResources,
    OpenProcess, OpenProcessToken, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, DETACHED_PROCESS, GR_GDIOBJECTS, GR_USEROBJECTS,
    PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
    STARTUPINFOW,
};
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GetClassNameW, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, BM_CLICK, GWL_STYLE,
    GW_OWNER, WS_CHILD, WS_DISABLED, WS_POPUP,
};

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Clone, Copy)]
pub struct MemoryThresholds {
    pub yellow_load_pct: u32,
    pub yellow_commit_pct: u32,
    pub red_load_pct: u32,
    pub critical_load_pct: u32,
    pub critical_avail_gb: f64,
    pub min_reserve_gb: f64,
    pub min_reserve_pct: f64,
}

impl Default for MemoryThresholds {
    fn default() -> Self {
        Self {
            yellow_load_pct: 80,
            yellow_commit_pct: 92,
            red_load_pct: 88,
            critical_load_pct: 93,
            critical_avail_gb: 2.0,
            min_reserve_gb: 4.0,
            min_reserve_pct: 0.15,
        }
    }
}

pub fn sample_machine(thresholds: &MemoryThresholds) -> Result<MachineSnapshot> {
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe {
        GlobalMemoryStatusEx(&mut mem).context("GlobalMemoryStatusEx failed")?;
    }

    let total_ram_gb = mem.ullTotalPhys as f64 / BYTES_PER_GB;
    let avail_gb = mem.ullAvailPhys as f64 / BYTES_PER_GB;
    let commit_limit_gb = mem.ullTotalPageFile as f64 / BYTES_PER_GB;
    let commit_avail_gb = mem.ullAvailPageFile as f64 / BYTES_PER_GB;
    let commit_used_gb = (commit_limit_gb - commit_avail_gb).max(0.0);
    let commit_load_pct = if mem.ullTotalPageFile > 0 {
        (((mem.ullTotalPageFile - mem.ullAvailPageFile) as f64 / mem.ullTotalPageFile as f64)
            * 100.0)
            .round() as u32
    } else {
        0
    };

    let temp_dir = std::env::temp_dir();
    let temp_disk_free_gb = free_disk_bytes(&temp_dir).unwrap_or(0) as f64 / BYTES_PER_GB;

    let mut warnings = Vec::new();
    let pressure = if mem.dwMemoryLoad >= thresholds.critical_load_pct
        || avail_gb < thresholds.critical_avail_gb
    {
        warnings.push("memory_critical".to_string());
        PressureLevel::Critical
    } else if mem.dwMemoryLoad >= thresholds.red_load_pct {
        warnings.push("memory_pressure_high".to_string());
        PressureLevel::Red
    } else if mem.dwMemoryLoad >= thresholds.yellow_load_pct
        || commit_load_pct >= thresholds.yellow_commit_pct
    {
        warnings.push("memory_pressure".to_string());
        PressureLevel::Yellow
    } else {
        PressureLevel::Green
    };

    if commit_load_pct >= thresholds.yellow_commit_pct {
        warnings.push("commit_pressure".to_string());
    }
    if temp_disk_free_gb < 5.0 {
        warnings.push("low_temp_disk".to_string());
    }

    Ok(MachineSnapshot {
        pressure,
        memory_load_pct: mem.dwMemoryLoad,
        total_ram_gb: round2(total_ram_gb),
        avail_gb: round2(avail_gb),
        commit_used_gb: round2(commit_used_gb),
        commit_limit_gb: round2(commit_limit_gb),
        commit_load_pct,
        temp_disk_free_gb: round2(temp_disk_free_gb),
        warnings,
        sampled_at: chrono::Utc::now(),
    })
}

pub fn free_disk_bytes(path: &Path) -> Result<u64> {
    let wide = to_wide_null(path.as_os_str());
    let mut free_avail = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_avail),
            Some(&mut total),
            Some(&mut total_free),
        )
        .context("GetDiskFreeSpaceExW failed")?;
    }
    Ok(free_avail)
}

pub fn sample_process_metrics(pid: u32) -> Result<InstanceMetrics> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid)
            .or_else(|_| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid))
            .with_context(|| format!("OpenProcess({pid}) failed"))?;

        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let mem_res = GetProcessMemoryInfo(
            handle,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        );
        let gdi_handles = GetGuiResources(handle, GR_GDIOBJECTS);
        let user_handles = GetGuiResources(handle, GR_USEROBJECTS);
        let _ = CloseHandle(handle);

        mem_res.with_context(|| format!("GetProcessMemoryInfo({pid}) failed"))?;

        Ok(InstanceMetrics {
            private_bytes: counters.PrivateUsage as u64,
            working_set_bytes: counters.WorkingSetSize as u64,
            peak_working_set_bytes: counters.PeakWorkingSetSize as u64,
            gdi_handles,
            user_handles,
            leaked_bytes: 0,
            pinned_runs: 0,
        })
    }
}

pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        ok && exit_code == STILL_ACTIVE.0 as u32
    }
}

pub fn snapshot_processes() -> Result<HashMap<u32, (u32, String)>> {
    let mut map = HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .context("CreateToolhelp32Snapshot failed")?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = OsString::from_wide(&entry.szExeFile[..len])
                    .to_string_lossy()
                    .into_owned();
                map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    Ok(map)
}

pub fn process_chain(pid: u32) -> (Option<u32>, Vec<String>) {
    let Ok(procs) = snapshot_processes() else {
        return (None, Vec::new());
    };
    let parent_pid = procs.get(&pid).map(|(ppid, _)| *ppid).filter(|&p| p != 0);
    let mut chain = Vec::new();
    let mut cur = pid;
    let mut depth = 0;
    while depth < 12 {
        let Some((ppid, name)) = procs.get(&cur) else {
            break;
        };
        chain.push(name.clone());
        if *ppid == 0 || *ppid == cur {
            break;
        }
        cur = *ppid;
        depth += 1;
    }
    chain.reverse();
    (parent_pid, chain)
}

pub fn running_revit_pids() -> Vec<u32> {
    let Ok(procs) = snapshot_processes() else {
        return Vec::new();
    };
    procs
        .into_iter()
        .filter(|(_, (_, name))| name.eq_ignore_ascii_case("Revit.exe"))
        .map(|(pid, _)| pid)
        .collect()
}

pub fn enumerate_revit_dialogs() -> Vec<DialogObservation> {
    let Ok(procs) = snapshot_processes() else {
        return Vec::new();
    };
    let mut target_pids: HashMap<u32, (String, bool)> = HashMap::new();
    for (pid, (_, name)) in procs {
        let lower = name.to_ascii_lowercase();
        if lower == "revit.exe" {
            target_pids.insert(pid, (name, false));
        } else if lower.starts_with("adsklicensing")
            || lower.starts_with("adskidentity")
            || lower.starts_with("adskaccessui")
        {
            target_pids.insert(pid, (name, true));
        }
    }

    if target_pids.is_empty() {
        return Vec::new();
    }

    struct EnumCtx {
        targets: HashMap<u32, (String, bool)>,
        found: Vec<DialogObservation>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Some((proc_name, is_licensing)) = ctx.targets.get(&pid) else {
            return BOOL(1);
        };

        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, &mut title_buf);
        let title = String::from_utf16_lossy(&title_buf[..title_len.max(0) as usize])
            .trim()
            .to_string();

        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        let class_name = String::from_utf16_lossy(&class_buf[..class_len.max(0) as usize]);

        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let owner = GetWindow(hwnd, GW_OWNER).unwrap_or(HWND(std::ptr::null_mut()));

        if title.is_empty()
            || title == "SECSplashWnd"
            || title.starts_with("Autodesk Revit 20")
            || title.ends_with("Monitor")
            || class_name.starts_with("Afx:")
        {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok() {
            let w = rect.right - rect.left;
            let h = rect.bottom - rect.top;
            if w < 100 || h < 60 {
                return BOOL(1);
            }
        }

        let is_std_dialog = class_name == "#32770";
        let owner_disabled = !owner.0.is_null()
            && ((GetWindowLongPtrW(owner, GWL_STYLE) as u32) & WS_DISABLED.0) != 0;
        let is_licensing_popup = *is_licensing && (style & WS_CHILD.0) == 0 && ((style & WS_POPUP.0) != 0 || !owner.0.is_null());

        if is_std_dialog || owner_disabled || is_licensing_popup {
            ctx.found.push(DialogObservation {
                pid,
                process_name: proc_name.clone(),
                hwnd: hwnd.0 as usize,
                title,
                class_name,
                is_licensing: *is_licensing,
                matched_rule: None,
                action_taken: None,
            });
        }
        BOOL(1)
    }

    let mut ctx = EnumCtx {
        targets: target_pids,
        found: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut ctx as *mut EnumCtx) as isize));
    }
    ctx.found
}

pub fn click_dialog_button(hwnd_val: usize, button_text: &str) -> bool {
    struct ChildCtx {
        needle: String,
        clicked: bool,
    }

    unsafe extern "system" fn enum_child(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut ChildCtx);
        let mut text_buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, &mut text_buf);
        if len > 0 {
            let text = String::from_utf16_lossy(&text_buf[..len as usize])
                .replace('&', "")
                .trim()
                .to_ascii_lowercase();
            if text == ctx.needle || text.contains(&ctx.needle) {
                let _ = PostMessageW(hwnd, BM_CLICK, WPARAM(0), LPARAM(0));
                ctx.clicked = true;
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    let mut ctx = ChildCtx {
        needle: button_text.replace('&', "").trim().to_ascii_lowercase(),
        clicked: false,
    };
    unsafe {
        let _ = EnumChildWindows(
            HWND(hwnd_val as *mut c_void),
            Some(enum_child),
            LPARAM((&mut ctx as *mut ChildCtx) as isize),
        );
    }
    ctx.clicked
}

pub fn resolve_unc_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.starts_with("\\\\") || trimmed.len() < 2 || trimmed.as_bytes()[1] != b':' {
        return trimmed.to_string();
    }
    let drive = format!("{}:", &trimmed[0..1]);
    let drive_wide = to_wide_null(drive.as_ref());
    let mut buf = vec![0u16; MAX_PATH as usize * 4];
    let mut len = buf.len() as u32;
    let err = unsafe {
        WNetGetConnectionW(
            PCWSTR(drive_wide.as_ptr()),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    if err.0 == 0 {
        let actual_len = buf.iter().position(|&c| c == 0).unwrap_or(len as usize);
        let unc_root = String::from_utf16_lossy(&buf[..actual_len]);
        let rest = &trimmed[2..];
        return format!("{}{}", unc_root.trim_end_matches('\\'), rest);
    }
    trimmed.to_string()
}

pub fn current_user_sid_string() -> Result<String> {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .context("OpenProcessToken failed")?;

        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        let mut buf = vec![0u8; needed as usize];
        let res = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        );
        let _ = CloseHandle(token);
        res.context("GetTokenInformation(TokenUser) failed")?;

        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_str = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid_str)
            .context("ConvertSidToStringSidW failed")?;

        let mut len = 0usize;
        while *sid_str.0.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str.0, len));
        let _ = LocalFree(HLOCAL(sid_str.0.cast()));
        Ok(s)
    }
}

pub struct CurrentUserSecurity {
    sd: PSECURITY_DESCRIPTOR,
}

impl CurrentUserSecurity {
    pub fn new() -> Result<Self> {
        let sid = current_user_sid_string()?;
        let sddl = format!("D:P(A;;GA;;;{sid})");
        let wide = to_wide_null(sddl.as_ref());
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed")?;
        }
        Ok(Self { sd })
    }

    pub fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.sd.0,
            bInheritHandle: BOOL(0),
        }
    }
}

impl Drop for CurrentUserSecurity {
    fn drop(&mut self) {
        if !self.sd.0.is_null() {
            unsafe {
                let _ = LocalFree(HLOCAL(self.sd.0));
            }
        }
    }
}

pub fn discover_revit_installs(addins_root_override: Option<&Path>) -> Vec<RevitInstall> {
    let mut installs = Vec::new();
    let default_addins_root = std::env::var_os("APPDATA")
        .map(|a| PathBuf::from(a).join("Autodesk").join("Revit").join("Addins"));
    let addins_root = addins_root_override
        .map(PathBuf::from)
        .or(default_addins_root);

    for year in SUPPORTED_YEARS {
        let install_dir = PathBuf::from(format!(r"C:\Program Files\Autodesk\Revit {year}"));
        let revit_exe = install_dir.join("Revit.exe");
        if !revit_exe.exists() {
            continue;
        }
        let revit_api_dll = install_dir.join("RevitAPI.dll");
        let target_tfm = detect_revit_tfm(year, &install_dir);
        let addin_id = addin_id_for_year(year).unwrap_or_default().to_string();
        let manifest_installed = addins_root
            .as_ref()
            .map(|r| r.join(year.to_string()).join("RvtHost.addin").exists())
            .unwrap_or(false);
        let addin_approved = check_addin_approval(year, &addin_id).unwrap_or(false);

        installs.push(RevitInstall {
            year,
            experimental: is_experimental_year(year),
            install_dir: install_dir.to_string_lossy().into_owned(),
            revit_exe: revit_exe.to_string_lossy().into_owned(),
            revit_api_dll: revit_api_dll.to_string_lossy().into_owned(),
            revit_api_version: None,
            target_tfm,
            addin_id,
            addin_manifest_installed: manifest_installed,
            addin_approved,
        });
    }
    installs
}

pub fn detect_revit_tfm(year: u16, install_dir: &Path) -> String {
    if uses_net_framework(year) {
        return default_tfm_for_year(year).to_string();
    }
    let rc_path = install_dir.join("RevitAPI.runtimeconfig.json");
    if let Ok(text) = std::fs::read_to_string(&rc_path) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(tfm) = json
                .get("runtimeOptions")
                .and_then(|r| r.get("tfm"))
                .and_then(|v| v.as_str())
            {
                return tfm.to_string();
            }
        }
    }
    default_tfm_for_year(year).to_string()
}

pub fn check_addin_approval(year: u16, addin_id: &str) -> Result<bool> {
    let subkey = format!(
        r"SOFTWARE\Autodesk\Revit\Autodesk Revit {year}\CodeSigning"
    );
    let value_name = addin_id
        .trim_matches(|c| c == '{' || c == '}')
        .to_ascii_lowercase();
    let subkey_w = to_wide_null(subkey.as_ref());
    let val_w = to_wide_null(value_name.as_ref());

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        );
        if status.0 != 0 {
            return Ok(false);
        }
        let mut data: u32 = 0;
        let mut data_len = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_DWORD;
        let q = RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some((&mut data as *mut u32).cast()),
            Some(&mut data_len),
        );
        let _ = RegCloseKey(hkey);
        Ok(q.0 == 0 && data == 1)
    }
}

pub fn set_addin_approval(year: u16, addin_id: &str) -> Result<()> {
    let subkey = format!(
        r"SOFTWARE\Autodesk\Revit\Autodesk Revit {year}\CodeSigning"
    );
    let value_name = addin_id
        .trim_matches(|c| c == '{' || c == '}')
        .to_ascii_lowercase();
    let subkey_w = to_wide_null(subkey.as_ref());
    let val_w = to_wide_null(value_name.as_ref());

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if status.0 != 0 {
            return Err(anyhow!(
                "RegCreateKeyExW({subkey}) failed with code {}",
                status.0
            ));
        }
        let value: u32 = 1;
        let bytes = value.to_le_bytes();
        let set_status = RegSetValueExW(hkey, PCWSTR(val_w.as_ptr()), 0, REG_DWORD, Some(&bytes));
        let _ = RegCloseKey(hkey);
        if set_status.0 != 0 {
            return Err(anyhow!(
                "RegSetValueExW({value_name}) failed with code {} (last error {:?})",
                set_status.0,
                GetLastError()
            ));
        }
    }
    Ok(())
}

pub fn spawn_detached_no_inherit(
    exe: &Path,
    args: &[String],
    extra_envs: &[(String, String)],
    detached_no_window: bool,
) -> Result<u32> {
    let mut cmdline = quote_win32_arg(&exe.to_string_lossy());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win32_arg(a));
    }
    let mut cmdline_w: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();
    let app_w = to_wide_null(exe.as_os_str());

    let env_block: Option<Vec<u16>> = if extra_envs.is_empty() {
        None
    } else {
        let mut map: std::collections::BTreeMap<String, (String, String)> =
            std::collections::BTreeMap::new();
        for (k, v) in std::env::vars() {
            map.insert(k.to_ascii_uppercase(), (k, v));
        }
        for (k, v) in extra_envs {
            map.insert(k.to_ascii_uppercase(), (k.clone(), v.clone()));
        }
        let mut block = Vec::new();
        for (_upper, (k, v)) in map {
            block.extend(k.encode_utf16());
            block.push('=' as u16);
            block.extend(v.encode_utf16());
            block.push(0);
        }
        block.push(0);
        Some(block)
    };

    let mut flags = PROCESS_CREATION_FLAGS(0);
    if detached_no_window {
        flags |= DETACHED_PROCESS | CREATE_NO_WINDOW;
    }
    if env_block.is_some() {
        flags |= CREATE_UNICODE_ENVIRONMENT;
    }

    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        let env_ptr = env_block
            .as_ref()
            .map(|b| b.as_ptr().cast::<c_void>());

        CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            PWSTR(cmdline_w.as_mut_ptr()),
            None,
            None,
            false,
            flags,
            env_ptr,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
        .map_err(|e| anyhow!("CreateProcessW({}) failed: {e}", exe.display()))?;

        let pid = pi.dwProcessId;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
        Ok(pid)
    }
}

fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn terminate_process_force(pid: u32) -> Result<bool> {
    if !is_process_alive(pid) {
        return Ok(true);
    }
    unsafe {
        let handle = match OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid) {
            Ok(h) => h,
            Err(_) => return Ok(!is_process_alive(pid)),
        };
        let term_res = TerminateProcess(handle, 1);
        if term_res.is_ok() {
            let _ = WaitForSingleObject(handle, 5000);
        }
        let _ = CloseHandle(handle);
        Ok(!is_process_alive(pid))
    }
}

pub fn current_desktop_name() -> String {
    unsafe {
        let hdesk = match GetThreadDesktop(GetCurrentThreadId()) {
            Ok(h) if !h.is_invalid() => h,
            _ => return "unknown".to_string(),
        };
        let mut buf = vec![0u8; 512];
        let mut needed: u32 = 0;
        if GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut needed),
        )
        .is_ok()
            && needed >= 2
        {
            let u16_count = ((needed as usize) / 2).min(buf.len() / 2);
            let mut u16s = Vec::with_capacity(u16_count);
            for i in 0..u16_count {
                let v = u16::from_le_bytes([buf[i * 2], buf[i * 2 + 1]]);
                if v == 0 {
                    break;
                }
                u16s.push(v);
            }
            return String::from_utf16_lossy(&u16s);
        }
        "unknown".to_string()
    }
}

const HKCU_RUN_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "RvtHarnessBroker";

pub fn set_autostart_broker(rvt_exe: &Path) -> Result<String> {
    let cmd = format!("\"{}\" daemon", rvt_exe.display());
    let subkey_w = to_wide_null(HKCU_RUN_KEY.as_ref());
    let val_w = to_wide_null(AUTOSTART_VALUE_NAME.as_ref());
    let data_w: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    let data_bytes: Vec<u8> = data_w.iter().flat_map(|u| u.to_le_bytes()).collect();

    unsafe {
        let mut hkey = HKEY::default();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if status.0 != 0 {
            return Err(anyhow!("RegCreateKeyExW(Run) failed with code {}", status.0));
        }
        let set_status = RegSetValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            0,
            REG_SZ,
            Some(&data_bytes),
        );
        let _ = RegCloseKey(hkey);
        if set_status.0 != 0 {
            return Err(anyhow!("RegSetValueExW({AUTOSTART_VALUE_NAME}) failed with code {}", set_status.0));
        }
    }
    Ok(cmd)
}

pub fn remove_autostart_broker() -> Result<bool> {
    let subkey_w = to_wide_null(HKCU_RUN_KEY.as_ref());
    let val_w = to_wide_null(AUTOSTART_VALUE_NAME.as_ref());
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr()), 0, KEY_SET_VALUE, &mut hkey).0 != 0 {
            return Ok(false);
        }
        let res = RegDeleteValueW(hkey, PCWSTR(val_w.as_ptr()));
        let _ = RegCloseKey(hkey);
        Ok(res.0 == 0)
    }
}

pub fn check_autostart_broker() -> Option<String> {
    let subkey_w = to_wide_null(HKCU_RUN_KEY.as_ref());
    let val_w = to_wide_null(AUTOSTART_VALUE_NAME.as_ref());
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr()), 0, KEY_READ, &mut hkey).0 != 0 {
            return None;
        }
        let mut data_len: u32 = 0;
        let q1 = RegQueryValueExW(hkey, PCWSTR(val_w.as_ptr()), None, None, None, Some(&mut data_len));
        if q1.0 != 0 || data_len < 2 {
            let _ = RegCloseKey(hkey);
            return None;
        }
        let mut bytes = vec![0u8; data_len as usize];
        let q2 = RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            None,
            Some(bytes.as_mut_ptr()),
            Some(&mut data_len),
        );
        let _ = RegCloseKey(hkey);
        if q2.0 != 0 {
            return None;
        }
        let u16_count = (data_len as usize) / 2;
        let mut u16s = Vec::with_capacity(u16_count);
        for i in 0..u16_count {
            let v = u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
            if v == 0 {
                break;
            }
            u16s.push(v);
        }
        Some(String::from_utf16_lossy(&u16s))
    }
}

pub fn current_user_and_machine() -> (String, String) {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "unknown".to_string());
    let machine = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string());
    (user, machine)
}

fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_machine_and_self_process() {
        let snap = sample_machine(&MemoryThresholds::default()).unwrap();
        assert!(snap.total_ram_gb > 0.0);
        assert!(snap.avail_gb >= 0.0);

        let pid = std::process::id();
        assert!(is_process_alive(pid));
        let metrics = sample_process_metrics(pid).unwrap();
        assert!(metrics.working_set_bytes > 0);

        let (_ppid, chain) = process_chain(pid);
        assert!(!chain.is_empty());
    }

    #[test]
    fn builds_current_user_security_descriptor() {
        let sid = current_user_sid_string().unwrap();
        assert!(sid.starts_with("S-1-"));
        let sec = CurrentUserSecurity::new().unwrap();
        let sa = sec.security_attributes();
        assert!(!sa.lpSecurityDescriptor.is_null());
    }

    #[test]
    fn discovers_installed_revit_versions_readonly() {
        let installs = discover_revit_installs(None);
        for inst in &installs {
            assert_eq!(inst.experimental, is_experimental_year(inst.year));
            if inst.year <= 2024 {
                assert_eq!(inst.target_tfm, "net48");
            }
            if inst.year == 2026 {
                assert!(inst.target_tfm == "net8.0" || inst.target_tfm == "net10.0");
            }
        }
    }

    #[test]
    fn detects_tfm_without_a_runtimeconfig() {
        let missing = Path::new(r"C:\rvt-no-such-revit-folder");
        for year in 2020..=2024 {
            assert_eq!(detect_revit_tfm(year, missing), "net48", "Revit {year}");
        }
        assert_eq!(detect_revit_tfm(2026, missing), "net8.0");
        assert_eq!(detect_revit_tfm(2027, missing), "net10.0");
    }

    #[test]
    fn local_drive_unc_passthrough() {
        assert_eq!(resolve_unc_path(r"C:\Temp\model.rvt"), r"C:\Temp\model.rvt");
        assert_eq!(
            resolve_unc_path(r"\\server\share\model.rvt"),
            r"\\server\share\model.rvt"
        );
    }
}
