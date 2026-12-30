use std::io::{self, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct HostAccelStatus {
    pub backend: String,
    pub available: bool,
    pub message: Option<String>,
    pub fix_command: Option<String>,
}

pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

pub fn command_exists(name: &str) -> bool {
    which::which(name).is_ok()
}

/// Hide the transient console window when spawning background helper processes on Windows.
pub fn configure_background_command(cmd: &mut Command) -> &mut Command {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

pub fn run_capture(program: &str, args: &[&str]) -> Result<Output> {
    let mut cmd = Command::new(program);
    configure_background_command(&mut cmd);
    cmd.args(args)
        .output()
        .with_context(|| format!("failed to spawn `{program}`"))
}

pub fn run_checked(program: &str, args: &[&str]) -> Result<String> {
    let output = run_capture(program, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!(
            "`{} {}` failed (exit {:?}): {}",
            program,
            args.join(" "),
            output.status.code(),
            detail
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("failed to bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

pub fn pick_free_port_at_least(min_port: u16) -> Result<u16> {
    let end = min_port.saturating_add(100);
    for port in min_port..=end {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Ok(listener.local_addr()?.port());
        }
    }
    bail!("could not find a free loopback TCP port in range {min_port}..={end}")
}

pub fn validate_resolution(res: &str) -> Result<(u32, u32)> {
    let Some((w_str, h_str)) = res.split_once('x') else {
        bail!("invalid resolution {res:?}: expected WIDTHxHEIGHT (e.g. 1920x1080)");
    };
    let w: u32 = w_str
        .parse()
        .with_context(|| format!("invalid width in resolution {res:?}"))?;
    let h: u32 = h_str
        .parse()
        .with_context(|| format!("invalid height in resolution {res:?}"))?;
    if !(320..=7680).contains(&w) || !(240..=4320).contains(&h) {
        bail!("resolution {w}x{h} out of supported range (320x240 .. 7680x4320)");
    }
    Ok((w, h))
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_ram_label(ram_mb: u32) -> String {
    if ram_mb.is_multiple_of(1024) {
        format!("{} GB", ram_mb / 1024)
    } else if ram_mb >= 1024 {
        format!("{:.1} GB", f64::from(ram_mb) / 1024.0)
    } else {
        format!("{ram_mb} MB")
    }
}

pub fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    let suffix = if default_yes { "[Y/n]" } else { "[y/N]" };
    let answer = prompt_line(&format!("{prompt} {suffix}: "))?;
    if answer.is_empty() {
        return Ok(default_yes);
    }
    Ok(matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes"))
}

pub fn host_cpus() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

pub fn host_ram_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(bytes / (1024 * 1024))
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("powershell");
        configure_background_command(&mut cmd);
        let out = cmd
            .args([
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let bytes: u64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(bytes / (1024 * 1024))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    #[cfg(unix)]
    {
        let out = Command::new("df")
            .args(["-kP", &probe.display().to_string()])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let cols: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
        let avail_kb: u64 = cols.get(3)?.parse().ok()?;
        Some(avail_kb.saturating_mul(1024))
    }
    #[cfg(target_os = "windows")]
    {
        let root = probe.to_string_lossy().to_string();
        let mut cmd = Command::new("powershell");
        configure_background_command(&mut cmd);
        let out = cmd
            .env("KANSO_DISK_PROBE", root)
            .args([
                "-NoProfile",
                "-Command",
                "$p = (Resolve-Path -LiteralPath $env:KANSO_DISK_PROBE).Path; $d = (Get-Item -LiteralPath $p).PSDrive; if ($d) { $d.Free }",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        None
    }
}

/// Build additional platform-specific QEMU binary search paths (Homebrew, Scoop, Chocolatey, Program Files).
pub fn extra_qemu_candidates(
    os: &str,
    name: &str,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
    user_profile: Option<&Path>,
    program_data: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    match os {
        "macos" => {
            out.push(PathBuf::from("/opt/homebrew/bin").join(name));
            out.push(PathBuf::from("/usr/local/bin").join(name));
        }
        "windows" => {
            let exe = if name.ends_with(".exe") {
                name.to_string()
            } else {
                format!("{name}.exe")
            };
            for base in [
                program_files,
                Some(Path::new(r"C:\Program Files")),
                program_files_x86,
            ]
            .into_iter()
            .flatten()
            {
                out.push(base.join("qemu").join(&exe));
            }
            if let Some(home) = user_profile {
                out.push(home.join("scoop").join("shims").join(&exe));
            }
            if let Some(pd) = program_data {
                out.push(pd.join("chocolatey").join("bin").join(&exe));
            }
        }
        _ => {}
    }
    out
}

pub fn find_qemu_tool(name: &str) -> Option<PathBuf> {
    if let Ok(path) = which::which(name) {
        return Some(path);
    }
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    let pd = std::env::var_os("ProgramData").map(PathBuf::from);
    extra_qemu_candidates(
        std::env::consts::OS,
        name,
        pf.as_deref(),
        pf_x86.as_deref(),
        home.as_deref(),
        pd.as_deref(),
    )
    .into_iter()
    .find(|candidate| candidate.is_file())
}

pub fn ovmf_candidates(
    os: &str,
    program_files: Option<&Path>,
    program_files_x86: Option<&Path>,
) -> Vec<(PathBuf, PathBuf)> {
    if os == "windows" {
        let mut bases: Vec<PathBuf> = Vec::new();
        for candidate in [
            program_files,
            Some(Path::new(r"C:\Program Files")),
            program_files_x86,
        ]
        .into_iter()
        .flatten()
        {
            if !bases.iter().any(|b| b == candidate) {
                bases.push(candidate.to_path_buf());
            }
        }
        let mut out = Vec::new();
        for base in bases {
            let share = base.join("qemu").join("share");
            out.push((
                share.join("edk2-x86_64-code.fd"),
                share.join("edk2-i386-vars.fd"),
            ));
            out.push((
                share.join("edk2-x86_64-code.fd"),
                share.join("OVMF_VARS.fd"),
            ));
            out.push((share.join("OVMF_CODE.fd"), share.join("OVMF_VARS.fd")));
        }
        return out;
    }

    let mut out = vec![
        (
            PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
            PathBuf::from("/usr/share/edk2/x64/OVMF_VARS.4m.fd"),
        ),
        (
            PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_CODE.4m.fd"),
            PathBuf::from("/usr/share/edk2-ovmf/x64/OVMF_VARS.4m.fd"),
        ),
        (
            PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.fd"),
            PathBuf::from("/usr/share/edk2/x64/OVMF_VARS.fd"),
        ),
        (
            PathBuf::from("/usr/share/OVMF/OVMF_CODE_4M.fd"),
            PathBuf::from("/usr/share/OVMF/OVMF_VARS_4M.fd"),
        ),
        (
            PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
            PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
        ),
        (
            PathBuf::from("/usr/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/usr/share/qemu/edk2-i386-vars.fd"),
        ),
    ];
    if os == "macos" {
        out.push((
            PathBuf::from("/opt/homebrew/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/opt/homebrew/share/qemu/edk2-i386-vars.fd"),
        ));
        out.push((
            PathBuf::from("/usr/local/share/qemu/edk2-x86_64-code.fd"),
            PathBuf::from("/usr/local/share/qemu/edk2-i386-vars.fd"),
        ));
    }
    out
}

pub fn find_ovmf_pair_in(candidates: &[(PathBuf, PathBuf)]) -> Option<(PathBuf, PathBuf)> {
    candidates
        .iter()
        .find(|(code, vars)| code.is_file() && vars.is_file())
        .cloned()
}

pub fn find_ovmf_pair() -> Option<(PathBuf, PathBuf)> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf_x86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let mut candidates = ovmf_candidates(std::env::consts::OS, pf.as_deref(), pf_x86.as_deref());
    if std::env::consts::OS == "windows" {
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            let scoop_share = home
                .join("scoop")
                .join("apps")
                .join("qemu")
                .join("current")
                .join("share");
            candidates.push((
                scoop_share.join("edk2-x86_64-code.fd"),
                scoop_share.join("edk2-i386-vars.fd"),
            ));
            candidates.push((
                scoop_share.join("edk2-x86_64-code.fd"),
                scoop_share.join("OVMF_VARS.fd"),
            ));
        }
    }
    if let Some(pair) = find_ovmf_pair_in(&candidates) {
        return Some(pair);
    }
    if let Some(qemu_path) = find_qemu_tool("qemu-system-x86_64") {
        if let Some(bin_dir) = qemu_path.parent() {
            let mut share_dirs = vec![bin_dir.join("share"), bin_dir.join("share").join("qemu")];
            if let Some(prefix) = bin_dir.parent() {
                share_dirs.push(prefix.join("share").join("qemu"));
                share_dirs.push(prefix.join("share"));
            }
            for dir in share_dirs {
                let code = dir.join("edk2-x86_64-code.fd");
                if code.is_file() {
                    for vars_name in ["edk2-x86_64-vars.fd", "edk2-i386-vars.fd", "OVMF_VARS.fd"] {
                        let vars = dir.join(vars_name);
                        if vars.is_file() {
                            return Some((code, vars));
                        }
                    }
                }
            }
        }
    }
    None
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
fn whpx_available() -> bool {
    use std::ffi::{c_char, c_void};
    type WhvGetCapabilityFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExA(
            lp_lib_file_name: *const c_char,
            h_file: *mut c_void,
            dw_flags: u32,
        ) -> *mut c_void;
        fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
        fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    }

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT: u32 = 0;

    unsafe {
        let module = LoadLibraryExA(
            c"WinHvPlatform.dll".as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if module.is_null() {
            return false;
        }
        let proc = GetProcAddress(module, c"WHvGetCapability".as_ptr());
        if proc.is_null() {
            FreeLibrary(module);
            return false;
        }
        let get_capability: WhvGetCapabilityFn = std::mem::transmute(proc);
        let mut present: i32 = 0;
        let mut written: u32 = 0;
        let hr = get_capability(
            WHV_CAPABILITY_CODE_HYPERVISOR_PRESENT,
            std::ptr::from_mut(&mut present).cast::<c_void>(),
            std::mem::size_of::<i32>() as u32,
            &mut written,
        );
        FreeLibrary(module);
        hr == 0 && present != 0
    }
}

pub fn check_host_accel() -> HostAccelStatus {
    let _os = std::env::consts::OS;
    let _arch = std::env::consts::ARCH;

    #[cfg(target_os = "linux")]
    {
        let kvm = Path::new("/dev/kvm");
        if !kvm.exists() {
            return HostAccelStatus {
                backend: "tcg".to_string(),
                available: false,
                message: Some(
                    "Hardware virtualization (/dev/kvm) was not detected. Enable VT-x / AMD-V in BIOS/UEFI for full speed."
                        .to_string(),
                ),
                fix_command: None,
            };
        }
        return match std::fs::OpenOptions::new().read(true).write(true).open(kvm) {
            Ok(_) => HostAccelStatus {
                backend: "kvm".to_string(),
                available: true,
                message: None,
                fix_command: None,
            },
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => HostAccelStatus {
                backend: "kvm".to_string(),
                available: false,
                message: Some(
                    "Hardware virtualization (/dev/kvm) needs user permission. Run this command and log back in for full speed."
                        .to_string(),
                ),
                fix_command: Some("sudo usermod -aG kvm \"$USER\"".to_string()),
            },
            Err(_) => HostAccelStatus {
                backend: "tcg".to_string(),
                available: false,
                message: Some(
                    "Hardware virtualization (/dev/kvm) is unavailable; running in software mode."
                        .to_string(),
                ),
                fix_command: None,
            },
        };
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        let _ = (_os, _arch);
        if whpx_available() {
            return HostAccelStatus {
                backend: "whpx".to_string(),
                available: true,
                message: None,
                fix_command: None,
            };
        }
        return HostAccelStatus {
            backend: "tcg".to_string(),
            available: false,
            message: Some(
                "Windows Hypervisor Platform (WHPX) is off — enabling it makes Kanso OS run at full speed after a restart."
                    .to_string(),
            ),
            fix_command: Some(
                "Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All"
                    .to_string(),
            ),
        };
    }

    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        let _ = (_os, _arch);
        let hv_ok = run_capture("sysctl", &["-n", "kern.hv_support"])
            .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "1")
            .unwrap_or(false);
        return HostAccelStatus {
            backend: if hv_ok { "hvf" } else { "tcg" }.to_string(),
            available: hv_ok,
            message: if hv_ok {
                None
            } else {
                Some(
                    "macOS Hypervisor.framework (HVF) is unavailable; using software mode."
                        .to_string(),
                )
            },
            fix_command: None,
        };
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let _ = (_os, _arch);
        return HostAccelStatus {
            backend: "tcg".to_string(),
            available: false,
            message: Some(
                "Apple Silicon Mac: running x86_64 Kanso OS with multi-threaded emulation (MTTCG). It works cleanly, just feels slower than on Intel/AMD PCs."
                    .to_string(),
            ),
            fix_command: None,
        };
    }

    #[allow(unreachable_code)]
    HostAccelStatus {
        backend: "tcg".to_string(),
        available: false,
        message: Some(format!(
            "No hardware acceleration preset for {_os}/{_arch}; using software mode."
        )),
        fix_command: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_extra_qemu_candidates_for_macos_and_windows() {
        let mac = extra_qemu_candidates("macos", "qemu-system-x86_64", None, None, None, None);
        assert!(mac
            .iter()
            .any(|p| p == Path::new("/opt/homebrew/bin/qemu-system-x86_64")));
        assert!(mac
            .iter()
            .any(|p| p == Path::new("/usr/local/bin/qemu-system-x86_64")));

        let win = extra_qemu_candidates(
            "windows",
            "qemu-system-x86_64",
            Some(Path::new(r"C:\Program Files")),
            None,
            Some(Path::new(r"C:\Users\alice")),
            Some(Path::new(r"C:\ProgramData")),
        );
        assert!(win.iter().any(
            |p| p.to_string_lossy().contains("scoop") && p.to_string_lossy().ends_with(".exe")
        ));
        assert!(win
            .iter()
            .any(|p| p.to_string_lossy().contains("chocolatey")));
    }

    #[test]
    fn validates_resolutions_and_formats_ram() {
        assert_eq!(validate_resolution("1920x1080").unwrap(), (1920, 1080));
        assert!(validate_resolution("100x100").is_err());
        assert_eq!(format_ram_label(4096), "4 GB");
        assert_eq!(format_ram_label(6144), "6 GB");
        assert_eq!(format_ram_label(2560), "2.5 GB");
        assert_eq!(format_ram_label(512), "512 MB");
    }

    #[test]
    fn resolves_ovmf_pair_in_temp_windows_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let share = tmp.path().join("qemu").join("share");
        std::fs::create_dir_all(&share).unwrap();
        let code = share.join("edk2-x86_64-code.fd");
        let vars = share.join("edk2-i386-vars.fd");
        std::fs::write(&code, b"code").unwrap();
        std::fs::write(&vars, b"vars").unwrap();

        let candidates = ovmf_candidates("windows", Some(tmp.path()), None);
        assert_eq!(find_ovmf_pair_in(&candidates), Some((code, vars)));
    }
}
