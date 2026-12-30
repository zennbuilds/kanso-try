use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::app::{self, GuiArgs};
use crate::cidata::{
    detect_host_keyboard, keyboard_label, normalize_keyboard, prepare_direct_kernel_boot,
    write_try_live_cidata_iso, DirectKernelBoot, SUPPORTED_KEYBOARDS,
};
use crate::host::{
    check_host_accel, command_exists, configure_background_command, expand_tilde, find_ovmf_pair,
    find_qemu_tool, format_bytes, format_ram_label, host_cpus, host_ram_mb, pick_free_port,
    pick_free_port_at_least, print_json, prompt_line, prompt_yes_no, shell_quote,
    validate_resolution, HostAccelStatus,
};
use crate::iso::{
    discover_isos_in_dirs, download_iso_release_cli, iso_filename_from_url,
    resolve_latest_iso_release, sidecar_sha256_path, DiscoveredIso, IsoRelease, KANSO_DOWNLOAD_URL,
};

pub const DEFAULT_RESOLUTION: &str = "1920x1080";

/// Real Kanso OS Hyprland shortcuts shown in the terminal summary and guided tour.
pub const KANSO_SHORTCUTS: &[(&str, &str)] = &[
    ("Super", "Open app launcher"),
    ("Super + S", "Switch desktop themes"),
    ("Super + Enter", "Open terminal"),
    ("Super + ,", "Open Settings"),
    ("Super + 2", "Switch workspace"),
    ("Super + P", "Command palette"),
    ("Super + Q", "Close window"),
];

/// Display viewer backend for `kanso-try`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewerMode {
    /// Use the built-in native Kanso Try Studio viewport (default on Linux, Windows, and macOS).
    #[default]
    Auto,
    /// Built-in native Kanso Try Studio viewport (zero virt-viewer dependency).
    Builtin,
    /// Launch QEMU with the native GTK window (CLI power-user option).
    Gtk,
    /// Launch QEMU with the SDL display (CLI power-user option).
    Sdl,
    /// Launch QEMU with the macOS Cocoa display (CLI power-user option).
    Cocoa,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResolvedViewer {
    Builtin,
    Gtk,
    Sdl,
    Cocoa,
}

#[derive(Debug, Parser)]
#[command(
    name = "kanso-try",
    version,
    about = "Try Kanso OS live in a seamless native window — nothing on your PC is changed"
)]
pub struct TryCli {
    /// Emit machine-readable JSON output (for non-interactive subcommands)
    #[arg(long, global = true)]
    pub json: bool,

    /// Force the terminal interface instead of opening the native app window
    #[arg(long, global = true)]
    pub cli: bool,

    #[command(subcommand)]
    pub command: Option<TryCommand>,
}

#[derive(Debug, Subcommand)]
pub enum TryCommand {
    /// Boot Kanso OS Live right away
    Start(StartArgs),
    /// Open the native Try Kanso OS Studio window
    Gui(GuiArgs),
    /// Check QEMU, UEFI firmware, hardware acceleration, audio backend, and cached ISO
    Doctor,
    /// Cleanly remove kanso-try, cached ISO, PATH entry, and optionally tools it installed
    Uninstall(TryUninstallArgs),
}

#[derive(Debug, Args, Default, Clone)]
pub struct StartArgs {
    /// Path to a local Kanso OS ISO file
    #[arg(long, conflicts_with = "iso_url")]
    pub iso: Option<PathBuf>,
    /// Direct HTTPS URL to a Kanso OS ISO (downloads and verifies .sha256 if available)
    #[arg(long, conflicts_with = "iso")]
    pub iso_url: Option<String>,
    /// Keyboard layout inside Kanso OS Live (e.g. us, uk, de, fr; auto-detected if omitted)
    #[arg(long)]
    pub keyboard: Option<String>,
    /// RAM in MB for the live VM (auto-tuned from host RAM if omitted)
    #[arg(long)]
    pub ram_mb: Option<u32>,
    /// CPU core count for the live VM (auto-tuned from host CPUs if omitted)
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Initial screen resolution as WIDTHxHEIGHT (default: 1920x1080)
    #[arg(long)]
    pub resolution: Option<String>,
    /// Start in fullscreen mode
    #[arg(long)]
    pub fullscreen: bool,
    /// Display viewer backend (auto uses the built-in native viewport on every OS)
    #[arg(long, value_enum, default_value_t = ViewerMode::Auto)]
    pub viewer: ViewerMode,
    /// Show the launch plan and QEMU command without starting the VM
    #[arg(long)]
    pub dry_run: bool,
    /// Accept defaults without interactive prompts where possible
    #[arg(short = 'y', long)]
    pub yes: bool,
}

#[derive(Debug, Args, Default, Clone)]
pub struct TryUninstallArgs {
    /// Skip confirmation prompts (removes cached ISOs unless `--keep-iso` is set; keeps tools unless `--remove-deps` is set)
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Show what would be removed without deleting anything
    #[arg(long)]
    pub dry_run: bool,
    /// Keep downloaded Kanso OS ISO files
    #[arg(long, conflicts_with = "remove_iso")]
    pub keep_iso: bool,
    /// Also remove downloaded Kanso OS ISO files
    #[arg(long, conflicts_with = "keep_iso")]
    pub remove_iso: bool,
    /// Keep QEMU even if kanso-try installed it
    #[arg(long, conflicts_with = "remove_deps")]
    pub keep_deps: bool,
    /// Also uninstall tools that kanso-try installed
    #[arg(long, conflicts_with = "keep_deps")]
    pub remove_deps: bool,
    /// Save the uninstall audit log to this file path
    #[arg(long)]
    pub save_log: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TryPaths {
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub downloads_dir: PathBuf,
}

impl TryPaths {
    pub fn resolve() -> Result<Self> {
        let home = dirs::home_dir().context("could not determine user home directory")?;
        let config_base = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
        let cache_base = dirs::cache_dir().unwrap_or_else(|| home.join(".cache"));
        let downloads_dir = dirs::download_dir().unwrap_or_else(|| home.join("Downloads"));
        let bin_dir = if cfg!(windows) {
            dirs::data_local_dir()
                .unwrap_or_else(|| home.join("AppData").join("Local"))
                .join("kanso-try")
                .join("bin")
        } else {
            home.join(".local").join("bin")
        };

        Ok(Self {
            config_dir: config_base.join("kanso-try"),
            cache_dir: cache_base.join("kanso-try"),
            bin_dir,
            downloads_dir,
        })
    }

    pub fn iso_dir(&self) -> PathBuf {
        self.cache_dir.join("iso")
    }

    pub fn state_file(&self) -> PathBuf {
        self.config_dir.join("state.json")
    }

    pub fn installed_bin(&self) -> PathBuf {
        self.bin_dir.join(if cfg!(windows) {
            "kanso-try.exe"
        } else {
            "kanso-try"
        })
    }
}

/// Minimal persisted state: user preferences + tracking of *only* system packages
/// that `kanso-try` itself installed so Uninstall can cleanly offer to remove them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TryState {
    #[serde(default)]
    pub installed_qemu: bool,
    #[serde(default)]
    pub installed_virt_viewer: bool,
    #[serde(default)]
    pub installed_packages: Vec<String>,
    #[serde(default)]
    pub keyboard: Option<String>,
    #[serde(default)]
    pub kanso_key_alias: Option<bool>,
    #[serde(default)]
    pub preferred_ram_mb: Option<u32>,
    #[serde(default)]
    pub preferred_cpus: Option<u32>,
    #[serde(default)]
    pub preferred_resolution: Option<String>,
    #[serde(default)]
    pub show_tour: Option<bool>,
}

impl TryState {
    pub fn load(paths: &TryPaths) -> Self {
        let Ok(raw) = fs::read_to_string(paths.state_file()) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self, paths: &TryPaths) -> Result<()> {
        fs::create_dir_all(&paths.config_dir)?;
        let raw = serde_json::to_string_pretty(self)? + "\n";
        fs::write(paths.state_file(), raw)?;
        Ok(())
    }

    pub fn has_tracked_tools(&self) -> bool {
        self.installed_qemu || self.installed_virt_viewer || !self.installed_packages.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSnapshot {
    pub had_qemu: bool,
    pub had_ovmf: bool,
}

impl ToolSnapshot {
    pub fn capture() -> Self {
        Self {
            had_qemu: find_qemu_tool("qemu-system-x86_64").is_some(),
            had_ovmf: find_ovmf_pair().is_some(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InstallPlan {
    pub label: String,
    pub display_command: String,
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuLaunchSpec {
    pub os: String,
    pub arch: String,
    pub accel_available: bool,
    pub title: String,
    pub cpus: u32,
    pub ram_mb: u32,
    pub width: u32,
    pub height: u32,
    pub ovmf_code: PathBuf,
    pub ovmf_vars: PathBuf,
    pub iso_path: PathBuf,
    pub fullscreen: bool,
    pub viewer: ResolvedViewer,
    pub vnc_port: Option<u16>,
    pub audio_backend: String,
    pub cidata_iso_path: Option<PathBuf>,
    pub qmp_port: Option<u16>,
    pub direct_boot: Option<DirectKernelBoot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryUninstallSummary {
    pub dry_run: bool,
    pub removed_isos: Vec<String>,
    pub kept_isos: Vec<String>,
    pub removed_paths: Vec<String>,
    pub path_cleaned: bool,
    pub deps_uninstall_attempted: bool,
    pub actions: Vec<String>,
    pub saved_log: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TryDoctorOutput {
    pub os: String,
    pub arch: String,
    pub qemu_installed: bool,
    pub ovmf_found: bool,
    pub default_viewer: ResolvedViewer,
    pub audio_backend: String,
    pub accel: HostAccelStatus,
    pub host_ram_mb: Option<u64>,
    pub recommended_ram_mb: u32,
    pub host_cpus: usize,
    pub recommended_cpus: u32,
    pub keyboard: String,
    pub cached_isos: Vec<DiscoveredIso>,
    pub tracked_tools: TryState,
}

struct TempSessionDir(PathBuf);

impl TempSessionDir {
    fn create() -> Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("kanso-try-live-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create temporary directory {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempSessionDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Running QEMU session owned by the native Kanso Try Studio window.
/// Cleans up QEMU and temporary `OVMF_VARS`/`CIDATA` files automatically on `Drop`.
pub struct QemuManagedSession {
    child: Child,
    pub pid: u32,
    pub vnc_port: u16,
    pub qmp_port: Option<u16>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    _tmp_dir: TempSessionDir,
}

impl QemuManagedSession {
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        self.child.try_wait().map_err(Into::into)
    }

    pub fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|lines| lines.join("\n"))
            .unwrap_or_default()
    }

    pub fn powerdown(&mut self) {
        if let Some(qmp) = self.qmp_port {
            let _ = send_qmp_command(qmp, "{\"execute\":\"system_powerdown\"}");
        }
    }

    pub fn reset(&mut self) {
        if let Some(qmp) = self.qmp_port {
            let _ = send_qmp_command(qmp, "{\"execute\":\"system_reset\"}");
        }
    }

    pub fn force_stop(&mut self) {
        if let Some(qmp) = self.qmp_port {
            if send_qmp_command(qmp, "{\"execute\":\"quit\"}").is_ok() {
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if self.child.try_wait().ok().flatten().is_some() {
                        return;
                    }
                    thread::sleep(Duration::from_millis(60));
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn shutdown_gracefully(&mut self, timeout: Duration) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        self.powerdown();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(80));
        }
        self.force_stop();
    }
}

impl Drop for QemuManagedSession {
    fn drop(&mut self) {
        self.shutdown_gracefully(Duration::from_millis(1200));
    }
}

pub fn run(paths: &TryPaths, cli: &TryCli) -> Result<()> {
    match &cli.command {
        None => {
            if !cli.cli && !cli.json && app::has_graphical_display() {
                app::run(paths, &GuiArgs::default())
            } else {
                run_interactive(paths)
            }
        }
        Some(TryCommand::Gui(args)) => app::run(paths, args),
        Some(TryCommand::Start(args)) => {
            if !cli.cli
                && !cli.json
                && !args.dry_run
                && matches!(args.viewer, ViewerMode::Auto | ViewerMode::Builtin)
                && app::has_graphical_display()
            {
                app::run(paths, &GuiArgs::from_start(args))
            } else {
                run_start(paths, args, cli.json)
            }
        }
        Some(TryCommand::Doctor) => run_doctor(paths, cli.json),
        Some(TryCommand::Uninstall(args)) => run_uninstall(paths, args, cli.json),
    }
}

pub fn recommended_try_ram_mb(host_ram_mb: Option<u64>) -> u32 {
    match host_ram_mb {
        Some(total) if total >= 32_768 => 6144,
        Some(total) if total >= 6_144 => 4096,
        Some(_) => 2048,
        None => 4096,
    }
}

pub fn recommended_try_cpus(available: usize) -> u32 {
    if available <= 2 {
        available.max(1) as u32
    } else {
        (available / 2).clamp(2, 4) as u32
    }
}

pub fn effective_keyboard(paths: &TryPaths, override_kb: Option<&str>) -> String {
    if let Some(kb) = override_kb {
        return normalize_keyboard(kb);
    }
    let state = TryState::load(paths);
    if let Some(saved) = state.keyboard {
        return normalize_keyboard(&saved);
    }
    detect_host_keyboard()
}

pub fn build_accel_args(os: &str, arch: &str, accel_available: bool) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let args = match (os, arch) {
        ("linux", _) if accel_available => {
            vec!["-enable-kvm", "-machine", "q35,accel=kvm", "-cpu", "host"]
        }
        ("linux", _) => {
            warnings.push(
                "Hardware virtualization (/dev/kvm) is unavailable; running in multi-threaded software mode (slower)."
                    .to_string(),
            );
            vec![
                "-machine",
                "q35",
                "-accel",
                "tcg,thread=multi,tb-size=512",
                "-cpu",
                "max",
            ]
        }
        ("windows", _) if accel_available => {
            vec!["-machine", "q35,accel=whpx:tcg", "-cpu", "max,l3-cache=off"]
        }
        ("windows", _) => {
            warnings.push(
                "Windows Hypervisor Platform (WHPX) is disabled; running in multi-threaded software mode (slower)."
                    .to_string(),
            );
            vec![
                "-machine",
                "q35",
                "-accel",
                "tcg,thread=multi,tb-size=512",
                "-cpu",
                "max",
            ]
        }
        ("macos", "x86_64") if accel_available => {
            vec!["-machine", "q35,accel=hvf", "-cpu", "host"]
        }
        ("macos", "aarch64") => {
            warnings.push(
                "Apple Silicon Mac: running x86_64 Kanso OS with multi-threaded emulation (MTTCG)."
                    .to_string(),
            );
            vec![
                "-machine",
                "q35",
                "-accel",
                "tcg,thread=multi,tb-size=512",
                "-cpu",
                "max",
            ]
        }
        _ => {
            warnings.push(format!(
                "No hardware acceleration preset for {os}/{arch}; using multi-threaded software emulation."
            ));
            vec![
                "-machine",
                "q35",
                "-accel",
                "tcg,thread=multi,tb-size=512",
                "-cpu",
                "max",
            ]
        }
    };
    (args.into_iter().map(String::from).collect(), warnings)
}

/// Select the best native QEMU audio driver for the current OS from `-audiodev help` output.
pub fn parse_best_audio_backend(os: &str, help_output: &str) -> String {
    let available: Vec<&str> = help_output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.ends_with(':'))
        .collect();
    let prefs: &[&str] = match os {
        "linux" => &["pipewire", "pa", "alsa"],
        "windows" => &["dsound", "sdl"],
        "macos" => &["coreaudio"],
        _ => &[],
    };
    for candidate in prefs {
        if available.iter().any(|a| a.eq_ignore_ascii_case(candidate)) {
            return (*candidate).to_string();
        }
    }
    "none".to_string()
}

pub fn detect_qemu_audio_backend() -> String {
    let Some(qemu_bin) = find_qemu_tool("qemu-system-x86_64") else {
        return "none".to_string();
    };
    let mut cmd = Command::new(qemu_bin);
    configure_background_command(&mut cmd);
    let Ok(out) = cmd.args(["-audiodev", "help"]).output() else {
        return "none".to_string();
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    parse_best_audio_backend(std::env::consts::OS, &text)
}

pub fn resolve_viewer_mode(requested: ViewerMode) -> ResolvedViewer {
    match requested {
        ViewerMode::Auto | ViewerMode::Builtin => ResolvedViewer::Builtin,
        ViewerMode::Gtk => ResolvedViewer::Gtk,
        ViewerMode::Sdl => ResolvedViewer::Sdl,
        ViewerMode::Cocoa => ResolvedViewer::Cocoa,
    }
}

fn qemu_opt_path(path: &Path) -> String {
    let raw = path.display().to_string();
    let clean = if cfg!(windows) {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            raw
        }
        .replace('\\', "/")
    } else {
        raw
    };
    clean.replace(',', ",,")
}

fn plain_tool_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if cfg!(windows) {
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{rest}");
        }
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
    }
    raw
}

pub fn build_qemu_args(spec: &QemuLaunchSpec) -> (Vec<String>, Vec<String>) {
    let (accel_args, warnings) = build_accel_args(&spec.os, &spec.arch, spec.accel_available);
    let mut args = Vec::with_capacity(64);

    args.push("-name".to_string());
    args.push(spec.title.clone());
    args.extend(accel_args);

    args.push("-smp".to_string());
    args.push(spec.cpus.to_string());
    args.push("-m".to_string());
    args.push(format!("{}M", spec.ram_mb));

    args.push("-device".to_string());
    args.push("virtio-balloon".to_string());

    // UEFI firmware (read-only code + ephemeral per-session vars copy)
    args.push("-drive".to_string());
    args.push(format!(
        "if=pflash,format=raw,readonly=on,file={}",
        qemu_opt_path(&spec.ovmf_code)
    ));
    args.push("-drive".to_string());
    args.push(format!(
        "if=pflash,format=raw,file={}",
        qemu_opt_path(&spec.ovmf_vars)
    ));

    // Boot directly from the Live ISO (no virtual hard disk)
    args.push("-boot".to_string());
    args.push("order=d".to_string());
    args.push("-cdrom".to_string());
    args.push(plain_tool_path(&spec.iso_path));

    if let Some(ref cidata) = spec.cidata_iso_path {
        args.push("-drive".to_string());
        args.push(format!(
            "file={},if=none,id=cidata,media=cdrom,format=raw,readonly=on",
            qemu_opt_path(cidata)
        ));
        args.push("-device".to_string());
        args.push("ide-cd,drive=cidata".to_string());
    }

    // Seamless absolute pointer + USB HID keyboard
    args.extend([
        "-device".to_string(),
        "usb-ehci".to_string(),
        "-device".to_string(),
        "usb-tablet".to_string(),
        "-device".to_string(),
        "usb-kbd".to_string(),
    ]);

    // Intel i915-safe rendering (NEVER virtio-vga-gl or gl=on) with generous VRAM for live resize.
    args.extend([
        "-device".to_string(),
        format!(
            "virtio-vga,edid=on,xres={},yres={},max_hostmem=268435456",
            spec.width, spec.height
        ),
        "-vga".to_string(),
        "none".to_string(),
    ]);

    match spec.viewer {
        ResolvedViewer::Builtin => {
            let vnc_port = spec.vnc_port.unwrap_or(5900);
            let vnc_display = vnc_port.saturating_sub(5900);
            args.extend([
                "-display".to_string(),
                "none".to_string(),
                "-vnc".to_string(),
                format!("127.0.0.1:{vnc_display}"),
            ]);
        }
        ResolvedViewer::Gtk => {
            let display_arg = if spec.fullscreen {
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on,full-screen=on"
            } else {
                "gtk,gl=off,grab-on-hover=on,zoom-to-fit=off,show-menubar=on"
            };
            args.extend(["-display".to_string(), display_arg.to_string()]);
        }
        ResolvedViewer::Cocoa => {
            args.extend(["-display".to_string(), "cocoa".to_string()]);
            if spec.fullscreen {
                args.push("-full-screen".to_string());
            }
        }
        ResolvedViewer::Sdl => {
            args.extend(["-display".to_string(), "sdl".to_string()]);
            if spec.fullscreen {
                args.push("-full-screen".to_string());
            }
        }
    }

    // Native host audio
    let backend = if spec.audio_backend.is_empty() {
        "none"
    } else {
        spec.audio_backend.as_str()
    };
    args.extend([
        "-audiodev".to_string(),
        format!("{backend},id=snd0"),
        "-device".to_string(),
        "ich9-intel-hda".to_string(),
        "-device".to_string(),
        "hda-duplex,audiodev=snd0".to_string(),
    ]);

    // Zero-config NAT networking
    args.extend([
        "-netdev".to_string(),
        "user,id=net0".to_string(),
        "-device".to_string(),
        "virtio-net-pci,netdev=net0".to_string(),
    ]);

    // Direct kernel boot bypasses the bootloader menu countdown when supported by the ISO.
    if let Some(ref db) = spec.direct_boot {
        args.push("-kernel".to_string());
        args.push(plain_tool_path(&db.kernel));
        args.push("-initrd".to_string());
        args.push(plain_tool_path(&db.initrd));
        args.push("-append".to_string());
        args.push(db.append.clone());
    }

    if let Some(qmp_port) = spec.qmp_port {
        args.extend([
            "-qmp".to_string(),
            format!("tcp:127.0.0.1:{qmp_port},server=on,wait=off"),
        ]);
    }

    (args, warnings)
}

pub fn discover_isos(paths: &TryPaths) -> Vec<DiscoveredIso> {
    let mut dirs = vec![(paths.iso_dir(), "kanso-try cache")];
    if let Some(cache_base) = paths.cache_dir.parent() {
        dirs.push((
            cache_base.join("kanso-lab").join("vm").join("iso"),
            "kanso-lab cache",
        ));
    }
    dirs.push((paths.downloads_dir.clone(), "Downloads"));
    discover_isos_in_dirs(&dirs)
}

pub fn reclaimable_bytes(paths: &TryPaths) -> u64 {
    let mut total = 0u64;
    for iso in discover_isos_in_dirs(&[(paths.iso_dir(), "kanso-try cache")]) {
        total = total.saturating_add(iso.size_bytes);
    }
    if let Ok(meta) = fs::metadata(paths.installed_bin()) {
        total = total.saturating_add(meta.len());
    }
    total
}

/// Detect a targeted 1-click install plan for QEMU (+ OVMF on Linux). Zero `virt-viewer` needed!
pub fn detect_missing_tools_install_plan(missing_qemu_or_ovmf: bool) -> Option<InstallPlan> {
    if !missing_qemu_or_ovmf {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        if command_exists("pacman") {
            let pkgs = ["qemu-desktop", "edk2-ovmf"];
            return Some(InstallPlan {
                label: "Arch Linux (pacman)".to_string(),
                display_command: format!("sudo pacman -S --needed --noconfirm {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args: vec![
                    "pacman".into(),
                    "-S".into(),
                    "--needed".into(),
                    "--noconfirm".into(),
                    "qemu-desktop".into(),
                    "edk2-ovmf".into(),
                ],
            });
        }
        if command_exists("apt-get") {
            let cmd =
                "sudo apt-get update && sudo apt-get install -y qemu-system-x86 qemu-utils ovmf";
            return Some(InstallPlan {
                label: "Debian / Ubuntu (apt)".to_string(),
                display_command: cmd.to_string(),
                program: "sh".to_string(),
                args: vec!["-c".to_string(), cmd.to_string()],
            });
        }
        if command_exists("dnf") {
            let pkgs = ["qemu-system-x86", "edk2-ovmf"];
            return Some(InstallPlan {
                label: "Fedora (dnf)".to_string(),
                display_command: format!("sudo dnf install -y {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args: vec![
                    "dnf".into(),
                    "install".into(),
                    "-y".into(),
                    "qemu-system-x86".into(),
                    "edk2-ovmf".into(),
                ],
            });
        }
        if command_exists("zypper") {
            let pkgs = ["qemu-x86", "qemu-ovmf-x86_64"];
            return Some(InstallPlan {
                label: "openSUSE (zypper)".to_string(),
                display_command: format!("sudo zypper install -y {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args: vec![
                    "zypper".into(),
                    "install".into(),
                    "-y".into(),
                    "qemu-x86".into(),
                    "qemu-ovmf-x86_64".into(),
                ],
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if command_exists("brew") {
            return Some(InstallPlan {
                label: "macOS (Homebrew)".to_string(),
                display_command: "brew install qemu".to_string(),
                program: "brew".to_string(),
                args: vec!["install".into(), "qemu".into()],
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            return Some(InstallPlan {
                label: "Windows (winget)".to_string(),
                display_command: "winget install --id SoftwareFreedomConservancy.QEMU --exact --accept-source-agreements --accept-package-agreements".to_string(),
                program: "winget".to_string(),
                args: vec![
                    "install".into(),
                    "--id".into(),
                    "SoftwareFreedomConservancy.QEMU".into(),
                    "--exact".into(),
                    "--accept-source-agreements".into(),
                    "--accept-package-agreements".into(),
                ],
            });
        }
    }

    None
}

pub fn record_installed_tools(paths: &TryPaths, before: ToolSnapshot) -> Result<TryState> {
    let after = ToolSnapshot::capture();
    let mut state = TryState::load(paths);

    let added_qemu = !before.had_qemu && after.had_qemu;
    let added_ovmf = !before.had_ovmf && after.had_ovmf;
    if added_qemu || added_ovmf {
        state.installed_qemu = true;
    }

    #[cfg(target_os = "linux")]
    {
        let mut pkgs = state.installed_packages.clone();
        let mut push_unique = |name: &str| {
            if !pkgs.iter().any(|p| p == name) {
                pkgs.push(name.to_string());
            }
        };
        if command_exists("pacman") {
            if added_qemu {
                push_unique("qemu-desktop");
            }
            if added_ovmf {
                push_unique("edk2-ovmf");
            }
        } else if command_exists("apt-get") {
            if added_qemu {
                push_unique("qemu-system-x86");
                push_unique("qemu-utils");
            }
            if added_ovmf {
                push_unique("ovmf");
            }
        } else if command_exists("dnf") {
            if added_qemu {
                push_unique("qemu-system-x86");
            }
            if added_ovmf {
                push_unique("edk2-ovmf");
            }
        } else if command_exists("zypper") {
            if added_qemu {
                push_unique("qemu-x86");
            }
            if added_ovmf {
                push_unique("qemu-ovmf-x86_64");
            }
        }
        state.installed_packages = pkgs;
    }

    state.save(paths)?;
    Ok(state)
}

/// Build an uninstall plan strictly for tools that `kanso-try` itself installed
/// (including legacy `installed_virt_viewer` records from earlier versions).
pub fn detect_tracked_tool_removal_plan(state: &TryState) -> Option<InstallPlan> {
    if !state.has_tracked_tools() {
        return None;
    }

    #[cfg(target_os = "linux")]
    {
        let mut pkgs = state.installed_packages.clone();
        if pkgs.is_empty() {
            if command_exists("pacman") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-desktop".into(), "edk2-ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("apt-get") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-system-x86".into(), "ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("dnf") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-system-x86".into(), "edk2-ovmf".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            } else if command_exists("zypper") {
                if state.installed_qemu {
                    pkgs.extend(["qemu-x86".into(), "qemu-ovmf-x86_64".into()]);
                }
                if state.installed_virt_viewer {
                    pkgs.push("virt-viewer".into());
                }
            }
        }
        if pkgs.is_empty() {
            return None;
        }
        let label = if state.installed_qemu && state.installed_virt_viewer {
            "QEMU + virt-viewer"
        } else if state.installed_virt_viewer {
            "virt-viewer"
        } else {
            "QEMU"
        };
        if command_exists("pacman") {
            let mut args = vec!["pacman".into(), "-Rns".into(), "--noconfirm".into()];
            args.extend(pkgs.iter().cloned());
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: format!("sudo pacman -Rns {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("apt-get") {
            let mut args = vec!["apt-get".into(), "remove".into(), "-y".into()];
            args.extend(pkgs.iter().cloned());
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: format!("sudo apt-get remove -y {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("dnf") {
            let mut args = vec!["dnf".into(), "remove".into(), "-y".into()];
            args.extend(pkgs.iter().cloned());
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: format!("sudo dnf remove -y {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args,
            });
        }
        if command_exists("zypper") {
            let mut args = vec!["zypper".into(), "remove".into(), "-y".into()];
            args.extend(pkgs.iter().cloned());
            return Some(InstallPlan {
                label: label.to_string(),
                display_command: format!("sudo zypper remove -y {}", pkgs.join(" ")),
                program: "sudo".to_string(),
                args,
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if state.installed_qemu && command_exists("brew") {
            return Some(InstallPlan {
                label: "QEMU".to_string(),
                display_command: "brew uninstall qemu".to_string(),
                program: "brew".to_string(),
                args: vec!["uninstall".into(), "qemu".into()],
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        if command_exists("winget") {
            let qemu_rm = "winget uninstall --id SoftwareFreedomConservancy.QEMU --exact";
            let vv_rm = "winget uninstall --id RedHat.VirtViewer --exact";
            return match (state.installed_qemu, state.installed_virt_viewer) {
                (true, true) => {
                    let combined = format!("{vv_rm} & {qemu_rm}");
                    Some(InstallPlan {
                        label: "QEMU + Virt-Viewer".to_string(),
                        display_command: combined.clone(),
                        program: "cmd".to_string(),
                        args: vec!["/C".into(), combined],
                    })
                }
                (true, false) => Some(InstallPlan {
                    label: "QEMU".to_string(),
                    display_command: qemu_rm.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "uninstall".into(),
                        "--id".into(),
                        "SoftwareFreedomConservancy.QEMU".into(),
                        "--exact".into(),
                    ],
                }),
                (false, true) => Some(InstallPlan {
                    label: "Virt-Viewer".to_string(),
                    display_command: vv_rm.to_string(),
                    program: "winget".to_string(),
                    args: vec![
                        "uninstall".into(),
                        "--id".into(),
                        "RedHat.VirtViewer".into(),
                        "--exact".into(),
                    ],
                }),
                (false, false) => None,
            };
        }
    }

    None
}

pub fn gui_install_command(plan: &InstallPlan) -> (String, Vec<String>) {
    if cfg!(target_os = "linux") && plan.program == "sudo" && command_exists("pkexec") {
        return ("pkexec".to_string(), plan.args.clone());
    }
    if cfg!(target_os = "linux") && plan.program == "sh" && command_exists("pkexec") {
        if let Some(cmd) = plan.args.get(1) {
            let un_sudo = cmd.replace("sudo ", "");
            return (
                "pkexec".to_string(),
                vec!["sh".to_string(), "-c".to_string(), un_sudo],
            );
        }
    }
    (plan.program.clone(), plan.args.clone())
}

/// Launch an elevated PowerShell prompt to enable Windows Hypervisor Platform (WHPX).
pub fn launch_enable_windows_whpx() -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "Start-Process powershell -Verb RunAs -ArgumentList '-NoExit','-Command','Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform -All'",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Failed to launch elevated PowerShell")?;
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        bail!("WHPX activation is only available on Windows");
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(next) = chars.next() {
                if next == '[' {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub fn parse_installer_progress_line(raw: &str) -> Option<(String, Option<u8>)> {
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || matches!(trimmed, "-" | "\\" | "|" | "/") {
        return None;
    }

    let mut percent: Option<u8> = None;
    let bytes = trimmed.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'%' {
            let mut end = i;
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let mut start = end;
            while start > 0 && bytes[start - 1].is_ascii_digit() {
                start -= 1;
            }
            if start < end {
                if let Ok(val) = trimmed[start..end].parse::<u8>() {
                    if val <= 100 {
                        percent = Some(val);
                    }
                }
            }
        }
    }

    if percent.is_none() {
        if let (Some(lp), Some(rp)) = (trimmed.find('('), trimmed.find(')')) {
            if lp < rp {
                if let Some((a, b)) = trimmed[lp + 1..rp].split_once('/') {
                    if let (Ok(done), Ok(total)) =
                        (a.trim().parse::<u64>(), b.trim().parse::<u64>())
                    {
                        if done <= total {
                            percent = done
                                .saturating_mul(100)
                                .checked_div(total)
                                .map(|p| p.min(100) as u8);
                        }
                    }
                }
            }
        }
    }

    let label = trimmed
        .chars()
        .filter(|c| !matches!(c, '█' | '▒' | '░' | '▓' | '■' | '□' | '▁'..='▇'))
        .collect::<String>();
    let compact = label.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return percent.map(|p| (format!("Downloading ({p}%)..."), Some(p)));
    }
    let truncated = if compact.chars().count() > 72 {
        let mut s: String = compact.chars().take(69).collect();
        s.push_str("...");
        s
    } else {
        compact
    };
    Some((truncated, percent))
}

pub fn format_installer_error(raw: &str, plan: &InstallPlan) -> String {
    let lower = raw.to_ascii_lowercase();
    if plan.label.contains("Arch Linux")
        && (lower.contains("failed retrieving file") || lower.contains("error: 404"))
    {
        return format!(
            "Your Arch package database is out of date (mirrors returned 404). Run `sudo pacman -Syu` in your terminal to refresh it, then try again — or run:\n{}",
            plan.display_command
        );
    }
    if lower.contains("dismissed")
        || lower.contains("authentication agent")
        || lower.contains("not authorized")
    {
        return "Permission request was cancelled. Click Install again to retry, or run the command manually in your terminal.".to_string();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return format!(
            "Installer did not finish. You can run this command manually:\n{}",
            plan.display_command
        );
    }
    if trimmed.chars().count() > 400 {
        let mut s: String = trimmed.chars().take(397).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_string()
    }
}

/// Spawn a managed headless QEMU Live session connected via loopback VNC + QMP.
#[allow(clippy::too_many_arguments)]
pub fn spawn_managed_live_session(
    iso_path: &Path,
    cache_dir: &Path,
    keyboard: &str,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
) -> Result<QemuManagedSession> {
    let (ovmf_code, ovmf_vars_src) =
        find_ovmf_pair().context("UEFI firmware (OVMF) was not found. Complete setup first.")?;
    let qemu_bin = find_qemu_tool("qemu-system-x86_64")
        .context("QEMU (qemu-system-x86_64) was not found. Complete setup first.")?;
    let (width, height) = validate_resolution(resolution)?;
    let vnc_port = pick_free_port_at_least(5900)?;
    let qmp_port = pick_free_port().ok();
    let audio_backend = detect_qemu_audio_backend();
    let accel = check_host_accel();

    let tmp_dir = TempSessionDir::create()?;
    let tmp_vars = tmp_dir.path().join("OVMF_VARS.fd");
    fs::copy(&ovmf_vars_src, &tmp_vars).with_context(|| {
        format!(
            "failed to copy UEFI vars from {} to {}",
            ovmf_vars_src.display(),
            tmp_vars.display()
        )
    })?;
    let cidata_iso = tmp_dir.path().join("cidata.iso");
    write_try_live_cidata_iso(&cidata_iso, keyboard)?;
    let direct_boot = prepare_direct_kernel_boot(iso_path, cache_dir);

    let spec = QemuLaunchSpec {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        accel_available: accel.available,
        title: "Kanso OS Live".to_string(),
        cpus,
        ram_mb,
        width,
        height,
        ovmf_code,
        ovmf_vars: tmp_vars,
        iso_path: iso_path.to_path_buf(),
        fullscreen: false,
        viewer: ResolvedViewer::Builtin,
        vnc_port: Some(vnc_port),
        audio_backend,
        cidata_iso_path: Some(cidata_iso),
        qmp_port,
        direct_boot,
    };

    let (args, _warnings) = build_qemu_args(&spec);
    let mut cmd = Command::new(&qemu_bin);
    configure_background_command(&mut cmd);
    let mut child = cmd
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to launch qemu-system-x86_64")?;

    let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    if let Some(stderr) = child.stderr.take() {
        let tail = Arc::clone(&stderr_tail);
        let _ = thread::Builder::new()
            .name("kanso-qemu-stderr".into())
            .spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    if let Ok(mut buf) = tail.lock() {
                        if buf.len() >= 16 {
                            buf.remove(0);
                        }
                        buf.push(line);
                    }
                }
            });
    }

    let pid = child.id();
    Ok(QemuManagedSession {
        child,
        pid,
        vnc_port,
        qmp_port,
        stderr_tail,
        _tmp_dir: tmp_dir,
    })
}

pub fn send_qmp_command(qmp_port: u16, command_json: &str) -> Result<()> {
    let addr = format!("127.0.0.1:{qmp_port}")
        .to_socket_addrs()?
        .next()
        .context("invalid QMP loopback address")?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .with_context(|| format!("failed to connect to QMP on 127.0.0.1:{qmp_port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    let _ = reader.read_line(&mut line)?;
    stream.write_all(b"{\"execute\":\"qmp_capabilities\"}\n")?;
    line.clear();
    let _ = reader.read_line(&mut line)?;
    stream.write_all(format!("{command_json}\n").as_bytes())?;
    stream.flush()?;
    Ok(())
}

pub fn ensure_vm_dependencies(paths: &TryPaths, interactive: bool) -> Result<(PathBuf, PathBuf)> {
    let missing_qemu = find_qemu_tool("qemu-system-x86_64").is_none();
    let ovmf = find_ovmf_pair();
    if !missing_qemu {
        if let Some(pair) = ovmf {
            return Ok(pair);
        }
    }

    let mut missing = Vec::new();
    if missing_qemu {
        missing.push("QEMU");
    }
    if ovmf.is_none() {
        missing.push("UEFI firmware (OVMF)");
    }

    println!();
    println!("Required tools missing: {}", missing.join(", "));
    if let Some(plan) = detect_missing_tools_install_plan(true) {
        println!("Install command ({}):", plan.label);
        println!("  {}", plan.display_command);
        if interactive && prompt_yes_no("Install these tools now?", true)? {
            let before = ToolSnapshot::capture();
            let status = Command::new(&plan.program)
                .args(&plan.args)
                .stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit())
                .status()
                .with_context(|| format!("failed to run `{}`", plan.display_command))?;
            if !status.success() {
                bail!("install command exited with status {:?}", status.code());
            }
            let _ = record_installed_tools(paths, before);
            if find_qemu_tool("qemu-system-x86_64").is_some() {
                if let Some(pair) = find_ovmf_pair() {
                    println!("  [ok] Required tools are ready.");
                    return Ok(pair);
                }
            }
            bail!(
                "install finished, but QEMU or UEFI firmware was not detected yet. Restart your terminal and run `kanso-try` again."
            );
        }
        bail!(
            "please install the required tools with:\n  {}\nthen run `kanso-try` again.",
            plan.display_command
        );
    }

    if cfg!(target_os = "windows") {
        bail!("please install QEMU (`winget install --id SoftwareFreedomConservancy.QEMU --exact`), then run `kanso-try` again.");
    }
    bail!("please install QEMU and OVMF/edk2 UEFI firmware, then run `kanso-try` again.");
}

pub fn render_qemu_command(spec: &QemuLaunchSpec) -> (String, Vec<String>) {
    let (args, warnings) = build_qemu_args(spec);
    let rendered = args
        .iter()
        .map(|arg| {
            if arg.chars().any(|c| {
                c.is_whitespace() || matches!(c, '(' | ')' | '\'' | '"' | '$' | '&' | ';' | '|')
            }) {
                shell_quote(arg)
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    (format!("qemu-system-x86_64 {rendered}"), warnings)
}

fn run_interactive(paths: &TryPaths) -> Result<()> {
    println!("Try Kanso OS");
    println!("Boot Kanso OS Live in a temporary window — nothing on your PC is changed.");
    let (ovmf_code, ovmf_vars_src) = ensure_vm_dependencies(paths, true)?;
    let accel = check_host_accel();
    if !accel.available {
        if let Some(msg) = accel.message {
            println!("\nNote: {msg}");
            if let Some(cmd) = accel.fix_command {
                println!("  {cmd}");
            }
        }
    }

    let mut keyboard = effective_keyboard(paths, None);
    let cached = discover_isos(paths);
    let ram_mb = recommended_try_ram_mb(host_ram_mb());
    let cpus = recommended_try_cpus(host_cpus());

    println!();
    if let Some(iso) = cached.first() {
        println!(
            "  Image:     {} ({}, ready)",
            iso.file_name,
            format_bytes(iso.size_bytes)
        );
    } else {
        println!("  Image:     Will download latest Kanso OS Live ISO automatically");
    }
    println!("  Keyboard:  {} ({})", keyboard_label(&keyboard), keyboard);
    println!(
        "  Memory:    {} RAM · {} CPUs",
        format_ram_label(ram_mb),
        cpus
    );
    println!();
    println!("Press Enter to start Kanso OS, [K] to change keyboard, or [U] to uninstall.");

    loop {
        let input = prompt_line("Action [Enter = Try Kanso OS / K / U]: ")?;
        if input.eq_ignore_ascii_case("k") {
            println!();
            for (idx, (code, label)) in SUPPORTED_KEYBOARDS.iter().enumerate() {
                let marker = if *code == keyboard { " (current)" } else { "" };
                println!("  [{:>2}] {:<10} {}{}", idx + 1, code, label, marker);
            }
            let raw = prompt_line(&format!("Layout number or code [{keyboard}]: "))?;
            if let Ok(num) = raw.parse::<usize>() {
                if (1..=SUPPORTED_KEYBOARDS.len()).contains(&num) {
                    keyboard = SUPPORTED_KEYBOARDS[num - 1].0.to_string();
                }
            } else if !raw.is_empty() {
                keyboard = normalize_keyboard(&raw);
            }
            let mut st = TryState::load(paths);
            st.keyboard = Some(keyboard.clone());
            let _ = st.save(paths);
            continue;
        }
        if input.eq_ignore_ascii_case("u") {
            return run_uninstall(paths, &TryUninstallArgs::default(), false);
        }
        if input.is_empty()
            || input.eq_ignore_ascii_case("y")
            || input.eq_ignore_ascii_case("start")
        {
            break;
        }
    }

    let iso = if let Some(first) = discover_isos(paths).first() {
        first.path.clone()
    } else {
        let rel = resolve_latest_iso_release()?;
        download_iso_release_cli(&paths.iso_dir(), &rel)?
    };
    let viewer = if cfg!(target_os = "macos") {
        ViewerMode::Cocoa
    } else {
        ViewerMode::Gtk
    };
    launch_external_cli(
        &ovmf_code,
        &ovmf_vars_src,
        &iso,
        &keyboard,
        ram_mb,
        cpus,
        DEFAULT_RESOLUTION,
        false,
        viewer,
        false,
    )
}

fn run_start(paths: &TryPaths, args: &StartArgs, _json: bool) -> Result<()> {
    let (ovmf_code, ovmf_vars_src) = ensure_vm_dependencies(paths, !args.yes)?;
    let ram_mb = args
        .ram_mb
        .unwrap_or_else(|| recommended_try_ram_mb(host_ram_mb()));
    let cpus = args
        .cpus
        .unwrap_or_else(|| recommended_try_cpus(host_cpus()));
    let resolution = args.resolution.as_deref().unwrap_or(DEFAULT_RESOLUTION);
    validate_resolution(resolution)?;
    let keyboard = effective_keyboard(paths, args.keyboard.as_deref());

    let iso = if args.dry_run {
        args.iso
            .clone()
            .unwrap_or_else(|| paths.iso_dir().join("kanso-os-latest-x86_64.iso"))
    } else if let Some(ref iso_path) = args.iso {
        let expanded = expand_tilde(&iso_path.display().to_string());
        if !expanded.is_file() {
            bail!("ISO file not found: {}", expanded.display());
        }
        expanded
    } else if let Some(ref url) = args.iso_url {
        let file_name = iso_filename_from_url(url)?;
        let rel = IsoRelease {
            version: "custom".into(),
            file_name,
            iso_url: url.clone(),
            sha256: None,
            sha256_url: Some(format!("{url}.sha256")),
            size_label: None,
            source: "direct URL".into(),
        };
        download_iso_release_cli(&paths.iso_dir(), &rel)?
    } else if let Some(existing) = discover_isos(paths).first() {
        existing.path.clone()
    } else {
        let rel = resolve_latest_iso_release()?;
        download_iso_release_cli(&paths.iso_dir(), &rel)?
    };

    launch_external_cli(
        &ovmf_code,
        &ovmf_vars_src,
        &iso,
        &keyboard,
        ram_mb,
        cpus,
        resolution,
        args.fullscreen,
        args.viewer,
        args.dry_run,
    )
}

#[allow(clippy::too_many_arguments)]
fn launch_external_cli(
    ovmf_code: &Path,
    ovmf_vars_src: &Path,
    iso: &Path,
    keyboard: &str,
    ram_mb: u32,
    cpus: u32,
    resolution: &str,
    fullscreen: bool,
    requested_viewer: ViewerMode,
    dry_run: bool,
) -> Result<()> {
    let (width, height) = validate_resolution(resolution)?;
    let viewer = resolve_viewer_mode(requested_viewer);
    let accel = check_host_accel();
    let vnc_port = if viewer == ResolvedViewer::Builtin {
        Some(pick_free_port_at_least(5900).unwrap_or(5900))
    } else {
        None
    };
    let qmp_port = if dry_run { None } else { pick_free_port().ok() };

    let tmp_dir = TempSessionDir::create()?;
    let tmp_vars = tmp_dir.path().join("OVMF_VARS.fd");
    if !dry_run {
        fs::copy(ovmf_vars_src, &tmp_vars)?;
    }
    let cidata_iso = tmp_dir.path().join("cidata.iso");
    if !dry_run {
        write_try_live_cidata_iso(&cidata_iso, keyboard)?;
    }

    let spec = QemuLaunchSpec {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        accel_available: accel.available,
        title: "Kanso OS Live".to_string(),
        cpus,
        ram_mb,
        width,
        height,
        ovmf_code: ovmf_code.to_path_buf(),
        ovmf_vars: tmp_vars,
        iso_path: iso.to_path_buf(),
        fullscreen,
        viewer,
        vnc_port,
        audio_backend: detect_qemu_audio_backend(),
        cidata_iso_path: Some(cidata_iso),
        qmp_port,
        direct_boot: None,
    };

    if dry_run {
        let (cmd, warnings) = render_qemu_command(&spec);
        for w in warnings {
            println!("warning: {w}");
        }
        println!("Dry run — QEMU command that would be executed:");
        println!("{cmd}");
        return Ok(());
    }

    let qemu_bin = find_qemu_tool("qemu-system-x86_64").context("QEMU not found")?;
    let (args, warnings) = build_qemu_args(&spec);
    for w in warnings {
        println!("Note: {w}");
    }
    let status = Command::new(&qemu_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to run QEMU")?;
    if !status.success() {
        bail!("QEMU exited with status {:?}", status.code());
    }
    Ok(())
}

fn run_doctor(paths: &TryPaths, json: bool) -> Result<()> {
    let out = TryDoctorOutput {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        qemu_installed: find_qemu_tool("qemu-system-x86_64").is_some(),
        ovmf_found: find_ovmf_pair().is_some(),
        default_viewer: resolve_viewer_mode(ViewerMode::Auto),
        audio_backend: detect_qemu_audio_backend(),
        accel: check_host_accel(),
        host_ram_mb: host_ram_mb(),
        recommended_ram_mb: recommended_try_ram_mb(host_ram_mb()),
        host_cpus: host_cpus(),
        recommended_cpus: recommended_try_cpus(host_cpus()),
        keyboard: effective_keyboard(paths, None),
        cached_isos: discover_isos(paths),
        tracked_tools: TryState::load(paths),
    };

    if json {
        return print_json(&out);
    }

    println!("kanso-try doctor ({}/{})", out.os, out.arch);
    println!(
        "  QEMU:         {}",
        if out.qemu_installed {
            "ready"
        } else {
            "missing"
        }
    );
    println!(
        "  UEFI (OVMF):  {}",
        if out.ovmf_found { "ready" } else { "missing" }
    );
    println!("  Viewer:       {:?}", out.default_viewer);
    println!("  Audio:        {}", out.audio_backend);
    println!(
        "  Acceleration: {} ({})",
        out.accel.backend,
        if out.accel.available {
            "active"
        } else {
            "software fallback"
        }
    );
    println!(
        "  Keyboard:     {} ({})",
        keyboard_label(&out.keyboard),
        out.keyboard
    );
    println!(
        "  Live memory:  {} RAM · {} CPUs",
        format_ram_label(out.recommended_ram_mb),
        out.recommended_cpus
    );
    if let Some(iso) = out.cached_isos.first() {
        println!(
            "  Cached ISO:   {} ({})",
            iso.file_name,
            format_bytes(iso.size_bytes)
        );
    } else {
        println!("  Cached ISO:   none yet (downloads on first launch)");
    }
    if let Some(ref msg) = out.accel.message {
        println!();
        println!("Note: {msg}");
        if let Some(ref cmd) = out.accel.fix_command {
            println!("  {cmd}");
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn remove_from_windows_user_path(bin_dir: &Path) -> bool {
    if !command_exists("powershell") {
        return false;
    }
    let dir_str = bin_dir.display().to_string();
    let script = r#"
$target = $env:KANSO_UNINSTALL_DIR.TrimEnd('\')
$current = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $current) { exit 2 }
$parts = $current.Split(';', [System.StringSplitOptions]::RemoveEmptyEntries)
$filtered = $parts | Where-Object { $_.TrimEnd('\').ToLowerInvariant() -ne $target.ToLowerInvariant() }
if ($filtered.Count -eq $parts.Count) { exit 2 }
[Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
exit 0
"#;
    let mut cmd = Command::new("powershell");
    configure_background_command(&mut cmd);
    cmd.env("KANSO_UNINSTALL_DIR", dir_str)
        .args(["-NoProfile", "-Command", script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn remove_from_windows_user_path(_bin_dir: &Path) -> bool {
    false
}

#[cfg(target_os = "windows")]
fn schedule_windows_self_delete(bin_path: &Path) {
    let exe = bin_path.display().to_string().replace('"', "");
    let parent = bin_path
        .parent()
        .map(|p| p.display().to_string().replace('"', ""))
        .unwrap_or_default();
    let cmd_str = if parent.is_empty() {
        format!("ping 127.0.0.1 -n 3 > NUL & del /F /Q \"{exe}\"")
    } else {
        format!("ping 127.0.0.1 -n 3 > NUL & del /F /Q \"{exe}\" & rmdir \"{parent}\" 2>NUL")
    };
    let mut cmd = Command::new("cmd");
    configure_background_command(&mut cmd);
    let _ = cmd
        .args(["/C", &cmd_str])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(not(target_os = "windows"))]
fn schedule_windows_self_delete(_bin_path: &Path) {}

fn write_audit_log(path: &Path, dry_run: bool, actions: &[String]) -> Result<()> {
    let mode = if dry_run { "dry-run" } else { "uninstall" };
    let mut body = format!("kanso-try {mode} log\n");
    for a in actions {
        body.push_str(&format!("- {a}\n"));
    }
    fs::write(path, body)?;
    Ok(())
}

pub fn uninstall_with_paths(
    paths: &TryPaths,
    args: &TryUninstallArgs,
    json: bool,
    interactive: bool,
    use_gui_elevation: bool,
) -> Result<TryUninstallSummary> {
    let state = TryState::load(paths);
    let cached_isos = discover_isos_in_dirs(&[(paths.iso_dir(), "kanso-try cache")]);
    let iso_bytes: u64 = cached_isos.iter().map(|i| i.size_bytes).sum();
    let installed_bin = paths.installed_bin();
    let tracked_removal = detect_tracked_tool_removal_plan(&state);

    if interactive && !args.yes && !args.dry_run && !json {
        println!("This will cleanly remove kanso-try from your system:");
        if !cached_isos.is_empty() && !args.keep_iso {
            println!(
                "  - Cached Kanso OS ISO ({}) in {}",
                format_bytes(iso_bytes),
                paths.iso_dir().display()
            );
        }
        if paths.cache_dir.exists() {
            println!("  - {}", paths.cache_dir.display());
        }
        if paths.config_dir.exists() {
            println!("  - {}", paths.config_dir.display());
        }
        if installed_bin.exists() {
            println!("  - {}", installed_bin.display());
        }
        if cfg!(windows) {
            println!("  - User PATH entry ({})", paths.bin_dir.display());
        }
        if !prompt_yes_no("Proceed with uninstalling kanso-try?", true)? {
            println!("Uninstall cancelled.");
            return Ok(TryUninstallSummary {
                dry_run: args.dry_run,
                removed_isos: Vec::new(),
                kept_isos: Vec::new(),
                removed_paths: Vec::new(),
                path_cleaned: false,
                deps_uninstall_attempted: false,
                actions: Vec::new(),
                saved_log: None,
            });
        }
    }

    let remove_isos = if cached_isos.is_empty() || args.keep_iso {
        false
    } else if args.remove_iso || args.yes || !interactive || args.dry_run {
        true
    } else {
        prompt_yes_no(
            &format!(
                "Remove cached Kanso OS ISO ({}) to free disk space?",
                format_bytes(iso_bytes)
            ),
            true,
        )?
    };

    let mut summary = TryUninstallSummary {
        dry_run: args.dry_run,
        removed_isos: Vec::new(),
        kept_isos: Vec::new(),
        removed_paths: Vec::new(),
        path_cleaned: false,
        deps_uninstall_attempted: false,
        actions: Vec::new(),
        saved_log: None,
    };

    let prefix = if args.dry_run {
        "would remove"
    } else {
        "removed"
    };

    if let Some(plan) = if args.keep_deps {
        None
    } else {
        tracked_removal
    } {
        let should_remove = if args.dry_run {
            false
        } else if args.remove_deps {
            true
        } else if !interactive || args.yes || json {
            false
        } else {
            println!();
            println!("kanso-try installed {} on this PC:", plan.label);
            println!("  {}", plan.display_command);
            prompt_yes_no(&format!("Also remove {}?", plan.label), false)?
        };
        if should_remove {
            summary.deps_uninstall_attempted = true;
            record_action(
                &mut summary.actions,
                format!("uninstalled {} ({})", plan.label, plan.display_command),
                json,
            );
            let (prog, cmd_args) = if use_gui_elevation {
                gui_install_command(&plan)
            } else {
                (plan.program.clone(), plan.args.clone())
            };
            let _ = Command::new(&prog)
                .args(&cmd_args)
                .stdin(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .stdout(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .stderr(if use_gui_elevation {
                    Stdio::null()
                } else {
                    Stdio::inherit()
                })
                .status();
        }
    }

    if paths.config_dir.exists() {
        if !args.dry_run {
            let _ = fs::remove_dir_all(&paths.config_dir);
        }
        record_action(
            &mut summary.actions,
            format!("{prefix} dir {}", paths.config_dir.display()),
            json,
        );
        summary
            .removed_paths
            .push(paths.config_dir.display().to_string());
    }

    if remove_isos {
        for iso in &cached_isos {
            if !args.dry_run {
                let _ = fs::remove_file(&iso.path);
                let sidecar = sidecar_sha256_path(&iso.path);
                if sidecar.exists() {
                    let _ = fs::remove_file(&sidecar);
                }
            }
            record_action(
                &mut summary.actions,
                format!("{prefix} ISO {}", iso.path.display()),
                json,
            );
            summary.removed_isos.push(iso.path.display().to_string());
            summary.removed_paths.push(iso.path.display().to_string());
        }
    } else {
        for iso in &cached_isos {
            record_action(
                &mut summary.actions,
                format!("kept ISO {}", iso.path.display()),
                json,
            );
            summary.kept_isos.push(iso.path.display().to_string());
        }
    }

    if paths.cache_dir.exists() && (remove_isos || cached_isos.is_empty()) {
        if !args.dry_run {
            let _ = fs::remove_dir_all(&paths.cache_dir);
        }
        record_action(
            &mut summary.actions,
            format!("{prefix} dir {}", paths.cache_dir.display()),
            json,
        );
        summary
            .removed_paths
            .push(paths.cache_dir.display().to_string());
    }

    if cfg!(windows) && !args.dry_run && remove_from_windows_user_path(&paths.bin_dir) {
        summary.path_cleaned = true;
        record_action(
            &mut summary.actions,
            format!("removed {} from User PATH", paths.bin_dir.display()),
            json,
        );
    }

    if installed_bin.exists() {
        if !args.dry_run && fs::remove_file(&installed_bin).is_err() {
            schedule_windows_self_delete(&installed_bin);
        }
        record_action(
            &mut summary.actions,
            format!("{prefix} file {}", installed_bin.display()),
            json,
        );
        summary
            .removed_paths
            .push(installed_bin.display().to_string());
    }

    if let Some(ref log_path) = args.save_log {
        write_audit_log(log_path, summary.dry_run, &summary.actions)?;
        summary.saved_log = Some(log_path.display().to_string());
    }

    Ok(summary)
}

fn run_uninstall(paths: &TryPaths, args: &TryUninstallArgs, json: bool) -> Result<()> {
    let summary = uninstall_with_paths(paths, args, json, !json, false)?;
    if json {
        return print_json(&summary);
    }
    if args.dry_run {
        println!("Dry run complete. No files were removed.");
    } else if !summary.actions.is_empty() {
        println!("kanso-try has been cleanly uninstalled.");
    }
    Ok(())
}

fn record_action(actions: &mut Vec<String>, entry: String, json: bool) {
    if !json {
        println!("  [uninstall] {entry}");
    }
    actions.push(entry);
}

pub fn kanso_download_url() -> &'static str {
    KANSO_DOWNLOAD_URL
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec(os: &str, arch: &str, accel: bool, viewer: ResolvedViewer) -> QemuLaunchSpec {
        QemuLaunchSpec {
            os: os.to_string(),
            arch: arch.to_string(),
            accel_available: accel,
            title: "Kanso OS Live".to_string(),
            cpus: 4,
            ram_mb: 4096,
            width: 1920,
            height: 1080,
            ovmf_code: PathBuf::from("/usr/share/edk2/x64/OVMF_CODE.4m.fd"),
            ovmf_vars: PathBuf::from("/tmp/OVMF_VARS.fd"),
            iso_path: PathBuf::from("/tmp/kanso-os-0.1.2-x86_64.iso"),
            fullscreen: false,
            viewer,
            vnc_port: Some(5905),
            audio_backend: "pipewire".to_string(),
            cidata_iso_path: Some(PathBuf::from("/tmp/cidata.iso")),
            qmp_port: Some(4444),
            direct_boot: None,
        }
    }

    #[test]
    fn qemu_args_use_builtin_vnc_audio_and_i915_safety() {
        let (args, warnings) = build_qemu_args(&sample_spec(
            "linux",
            "x86_64",
            true,
            ResolvedViewer::Builtin,
        ));
        assert!(warnings.is_empty());
        assert!(args.contains(&"-enable-kvm".to_string()));
        assert!(args.windows(2).any(|w| w == ["-machine", "q35,accel=kvm"]));
        assert!(args.windows(2).any(|w| w == ["-display", "none"]));
        assert!(args.windows(2).any(|w| w == ["-vnc", "127.0.0.1:5"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-audiodev", "pipewire,id=snd0"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-device", "hda-duplex,audiodev=snd0"]));
        assert!(args.iter().any(|a| a.contains("max_hostmem=268435456")));
        assert!(!args.iter().any(|a| a.contains("virtio-vga-gl")));
        assert!(!args.iter().any(|a| a.contains("gl=on")));
    }

    #[test]
    fn accel_args_enable_mttcg_fallback_and_whpx_fallback() {
        let (win_ok, win_warn) = build_accel_args("windows", "x86_64", true);
        assert!(win_warn.is_empty());
        assert!(win_ok.iter().any(|a| a == "q35,accel=whpx:tcg"));

        let (win_off, win_off_warn) = build_accel_args("windows", "x86_64", false);
        assert!(!win_off_warn.is_empty());
        assert!(win_off.iter().any(|a| a.contains("thread=multi")));

        let (mac_arm, mac_arm_warn) = build_accel_args("macos", "aarch64", false);
        assert!(!mac_arm_warn.is_empty());
        assert!(mac_arm.iter().any(|a| a.contains("tb-size=512")));

        let (mac_intel, mac_intel_warn) = build_accel_args("macos", "x86_64", true);
        assert!(mac_intel_warn.is_empty());
        assert!(mac_intel
            .windows(2)
            .any(|w| w == ["-machine", "q35,accel=hvf"]));
        assert!(mac_intel.windows(2).any(|w| w == ["-cpu", "host"]));
    }

    #[test]
    fn qemu_args_preserve_spaces_and_escape_commas_with_direct_boot() {
        let mut spec = sample_spec("windows", "x86_64", true, ResolvedViewer::Builtin);
        spec.ovmf_code = PathBuf::from(r"C:\Program Files\qemu\share\edk2-x86_64-code.fd");
        spec.ovmf_vars = PathBuf::from(r"C:\Users\Jane, Doe\Temp\OVMF_VARS.fd");
        spec.iso_path = PathBuf::from(r"C:\Users\Jane Doe\Downloads\kanso-os-0.1.3-x86_64.iso");
        spec.cidata_iso_path = Some(PathBuf::from(r"C:\Users\Jane, Doe\Temp\cidata.iso"));
        spec.audio_backend = "dsound".to_string();
        spec.direct_boot = Some(DirectKernelBoot {
            kernel: PathBuf::from(r"C:\Users\Jane Doe\AppData\Local\kanso-try\boot\vmlinuz"),
            initrd: PathBuf::from(r"C:\Users\Jane Doe\AppData\Local\kanso-try\boot\initramfs"),
            append: "archisobasedir=kanso quiet".to_string(),
        });

        let (args, warnings) = build_qemu_args(&spec);
        assert!(warnings.is_empty());
        assert!(args
            .iter()
            .any(|a| a.contains("Jane,, Doe") && a.contains("OVMF_VARS.fd")));
        assert!(args
            .iter()
            .any(|a| a.contains("Jane,, Doe") && a.contains("cidata.iso")));
        assert!(args.windows(2).any(|w| w
            == [
                "-cdrom",
                r"C:\Users\Jane Doe\Downloads\kanso-os-0.1.3-x86_64.iso"
            ]));
        assert!(args.windows(2).any(|w| w
            == [
                "-kernel",
                r"C:\Users\Jane Doe\AppData\Local\kanso-try\boot\vmlinuz"
            ]));
        assert!(args.windows(2).any(|w| w
            == [
                "-initrd",
                r"C:\Users\Jane Doe\AppData\Local\kanso-try\boot\initramfs"
            ]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-append", "archisobasedir=kanso quiet"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-audiodev", "dsound,id=snd0"]));
    }

    #[test]
    fn selects_best_audio_backend_per_platform() {
        let help = "Available audio drivers:\nnone\nalsa\npa\npipewire\n";
        assert_eq!(parse_best_audio_backend("linux", help), "pipewire");
        assert_eq!(
            parse_best_audio_backend("windows", "none\nsdl\ndsound\n"),
            "dsound"
        );
        assert_eq!(
            parse_best_audio_backend("macos", "none\ncoreaudio\n"),
            "coreaudio"
        );
        assert_eq!(parse_best_audio_backend("linux", "none\n"), "none");
    }

    #[test]
    fn auto_viewer_always_resolves_to_builtin() {
        assert_eq!(
            resolve_viewer_mode(ViewerMode::Auto),
            ResolvedViewer::Builtin
        );
        assert_eq!(
            resolve_viewer_mode(ViewerMode::Builtin),
            ResolvedViewer::Builtin
        );
    }

    #[test]
    fn parses_installer_progress_and_arch_404_errors() {
        assert_eq!(
            parse_installer_progress_line("qemu-desktop-9.2  64%"),
            Some(("qemu-desktop-9.2 64%".into(), Some(64)))
        );
        assert_eq!(
            parse_installer_progress_line("(2/4) installing edk2-ovmf"),
            Some(("(2/4) installing edk2-ovmf".into(), Some(50)))
        );
        let plan = InstallPlan {
            label: "Arch Linux (pacman)".into(),
            display_command: "sudo pacman -S --needed --noconfirm qemu-desktop edk2-ovmf".into(),
            program: "sudo".into(),
            args: vec![],
        };
        let msg = format_installer_error(
            "error: failed retrieving file 'qemu.pkg.tar.zst' : 404",
            &plan,
        );
        assert!(msg.contains("sudo pacman -Syu"));
    }

    #[test]
    fn uninstall_never_claims_kanso_lab_cache_and_cleans_own_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_base = tmp.path().join("cache");
        let paths = TryPaths {
            config_dir: tmp.path().join("config").join("kanso-try"),
            cache_dir: cache_base.join("kanso-try"),
            bin_dir: tmp.path().join("bin"),
            downloads_dir: tmp.path().join("downloads"),
        };
        let lab_iso_dir = cache_base.join("kanso-lab").join("vm").join("iso");
        fs::create_dir_all(&lab_iso_dir).unwrap();
        fs::write(
            lab_iso_dir.join("kanso-os-0.1.2-x86_64.iso"),
            vec![0u8; 4096],
        )
        .unwrap();
        assert_eq!(reclaimable_bytes(&paths), 0);

        fs::create_dir_all(paths.iso_dir()).unwrap();
        fs::create_dir_all(&paths.bin_dir).unwrap();
        let own_iso = paths.iso_dir().join("kanso-os-0.1.2-x86_64.iso");
        fs::write(&own_iso, vec![0u8; 2048]).unwrap();
        fs::write(paths.installed_bin(), b"bin").unwrap();
        TryState::default().save(&paths).unwrap();

        let summary = uninstall_with_paths(
            &paths,
            &TryUninstallArgs {
                yes: true,
                keep_deps: true,
                ..Default::default()
            },
            true,
            false,
            false,
        )
        .unwrap();
        assert_eq!(summary.removed_isos.len(), 1);
        assert!(!own_iso.exists());
        assert!(!paths.cache_dir.exists());
        assert!(!paths.config_dir.exists());
        assert!(!paths.installed_bin().exists());
        assert!(lab_iso_dir.join("kanso-os-0.1.2-x86_64.iso").exists());
    }
}
