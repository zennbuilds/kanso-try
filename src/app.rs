use std::collections::HashSet;
use std::io::{Read, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::Args;
use egui::{
    Align, Align2, Color32, ColorImage, CornerRadius, FontId, Id, Layout, Pos2, Rect, RichText,
    Stroke, TextureHandle, TextureOptions, Vec2,
};
use glutin::context::{
    ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext,
};
use glutin::display::{GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use raw_window_handle::HasWindowHandle;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowAttributes, WindowId};

use crate::capture::{self, KeyboardCapture};
use crate::cidata::SUPPORTED_KEYBOARDS;
use crate::host::{
    check_host_accel, configure_background_command, find_ovmf_pair, find_qemu_tool, format_bytes,
    format_ram_label, host_cpus, host_ram_mb, HostAccelStatus,
};
use crate::iso::{
    download_iso_release_with_progress_cancellable, resolve_latest_iso_release, DownloadProgress,
    IsoRelease, DOWNLOAD_CANCELLED_MSG, KANSO_DOWNLOAD_URL,
};
use crate::rfb::{self, xt, BootStage, RfbClient, RfbCommand, RfbUpdate};
use crate::theme::{self, palette, with_alpha};
use crate::vm::{
    detect_missing_tools_install_plan, detect_qemu_audio_backend, detect_tracked_tool_removal_plan,
    discover_isos, effective_keyboard, format_installer_error, gui_install_command,
    launch_enable_windows_whpx, parse_installer_progress_line, reclaimable_bytes,
    recommended_try_cpus, recommended_try_ram_mb, record_installed_tools,
    spawn_managed_live_session, uninstall_with_paths, InstallPlan, QemuManagedSession, StartArgs,
    ToolSnapshot, TryPaths, TryState, TryUninstallArgs, DEFAULT_RESOLUTION,
};

#[derive(Debug, Args, Default, Clone)]
pub struct GuiArgs {
    /// Start in fullscreen mode
    #[arg(long)]
    pub fullscreen: bool,
    /// Path to a local Kanso OS ISO file
    #[arg(long)]
    pub iso: Option<PathBuf>,
    /// Keyboard layout inside Kanso OS Live (e.g. us, uk, de, fr)
    #[arg(long)]
    pub keyboard: Option<String>,
    /// Initial resolution as WIDTHxHEIGHT or "auto"
    #[arg(long)]
    pub resolution: Option<String>,
    /// RAM in MB for the live VM
    #[arg(long)]
    pub ram_mb: Option<u32>,
    /// CPU core count for the live VM
    #[arg(long)]
    pub cpus: Option<u32>,
    /// Start with the interactive guided tour collapsed
    #[arg(long)]
    pub no_tour: bool,
    /// Immediately begin downloading/booting when opened (used by `kanso-try start`)
    #[arg(skip)]
    pub auto_launch: bool,
}

impl GuiArgs {
    pub fn from_start(args: &StartArgs) -> Self {
        Self {
            fullscreen: args.fullscreen,
            iso: args.iso.clone(),
            keyboard: args.keyboard.clone(),
            resolution: args.resolution.clone(),
            ram_mb: args.ram_mb,
            cpus: args.cpus,
            no_tour: false,
            auto_launch: true,
        }
    }
}

pub fn has_graphical_display() -> bool {
    if cfg!(target_os = "windows") || cfg!(target_os = "macos") {
        return true;
    }
    if std::env::var_os("SSH_CONNECTION").is_some()
        && std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
    {
        return false;
    }
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

pub fn run(paths: &TryPaths, args: &GuiArgs) -> Result<()> {
    capture::detach_console_if_standalone();

    #[cfg(target_os = "macos")]
    let event_loop = {
        use winit::platform::macos::EventLoopBuilderExtMacOS;
        EventLoop::<AppEvent>::with_user_event()
            .with_default_menu(false)
            .build()?
    };
    #[cfg(not(target_os = "macos"))]
    let event_loop = EventLoop::<AppEvent>::with_user_event().build()?;

    let proxy = event_loop.create_proxy();
    let mut app = TryApp::new(paths.clone(), args.clone(), proxy);
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[derive(Debug)]
enum AppEvent {
    Redraw(Duration),
    Wake,
}

enum BgMessage {
    ReleaseResolved(Option<IsoRelease>),
    InstallProgress {
        message: String,
        percent: Option<u8>,
    },
    InstallFinished(std::result::Result<(), String>),
    DownloadProgress {
        phase: String,
        message: String,
        bytes_done: u64,
        bytes_total: Option<u64>,
        speed_bps: Option<u64>,
        eta_secs: Option<u64>,
    },
    DownloadFinished(std::result::Result<PathBuf, String>, bool),
    UninstallFinished(std::result::Result<(), String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Setup,
    Welcome,
    Installing,
    Downloading,
    Running,
    WrapUp,
    Uninstalling,
    Uninstalled,
    Error,
}

struct TourMission {
    id: &'static str,
    title: &'static str,
    keys_label: &'static str,
    combo: &'static [u32],
}

const TOUR_MISSIONS: &[TourMission] = &[
    TourMission {
        id: "launcher",
        title: "Open App Launcher",
        keys_label: "Super",
        combo: &[xt::SUPER_L],
    },
    TourMission {
        id: "themes",
        title: "Switch Themes",
        keys_label: "Super + S",
        combo: &[xt::SUPER_L, xt::KEY_S],
    },
    TourMission {
        id: "terminal",
        title: "Open Terminal",
        keys_label: "Super + Enter",
        combo: &[xt::SUPER_L, xt::ENTER],
    },
    TourMission {
        id: "settings",
        title: "Open Settings",
        keys_label: "Super + ,",
        combo: &[xt::SUPER_L, xt::COMMA],
    },
    TourMission {
        id: "workspace",
        title: "Jump to Workspace 2",
        keys_label: "Super + 2",
        combo: &[xt::SUPER_L, xt::DIGIT_2],
    },
    TourMission {
        id: "palette",
        title: "Command Palette",
        keys_label: "Super + P",
        combo: &[xt::SUPER_L, xt::KEY_P],
    },
];

fn host_meta_key() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else if cfg!(target_os = "windows") {
        "Win"
    } else {
        "Super"
    }
}

fn host_meta_key_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd key"
    } else if cfg!(target_os = "windows") {
        "Win key"
    } else {
        "Super key"
    }
}

fn host_right_alt_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Right Option"
    } else {
        "Right Alt"
    }
}

fn localize_shortcut(keys_label: &str) -> String {
    let meta = host_meta_key();
    if meta == "Super" {
        keys_label.to_string()
    } else {
        keys_label.replace("Super", meta)
    }
}

fn boot_tip_for_index(idx: usize) -> String {
    let meta = host_meta_key();
    match idx % 4 {
        0 => format!("Tip: Tap {meta} inside Kanso OS to open the app launcher."),
        1 => format!("Tip: Press {meta} + S to switch desktop themes live."),
        2 => "Tip: Press Right Ctrl anytime to return keyboard focus to your desktop.".to_string(),
        _ => "Tip: Press F11 for fullscreen - move your cursor to the top edge for controls."
            .to_string(),
    }
}

struct GlutinWindowContext {
    // Drop GL resources before the native window/surface.
    gl_context: PossiblyCurrentContext,
    gl_surface: Surface<WindowSurface>,
    gl_display: glutin::display::Display,
    window: Window,
}

impl GlutinWindowContext {
    unsafe fn new(event_loop: &ActiveEventLoop) -> Self {
        let mut win_attrs = WindowAttributes::default()
            .with_title("Try Kanso OS")
            .with_resizable(true)
            .with_inner_size(LogicalSize::new(1220.0, 780.0))
            .with_min_inner_size(LogicalSize::new(640.0, 480.0))
            .with_visible(false);
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            win_attrs = WindowAttributesExtWayland::with_name(win_attrs, "kanso-try", "kanso-try");
            win_attrs = WindowAttributesExtX11::with_name(win_attrs, "kanso-try", "kanso-try");
        }
        if let Some(icon) = theme::build_window_icon() {
            win_attrs = win_attrs.with_window_icon(Some(icon));
        }

        let template = glutin::config::ConfigTemplateBuilder::new()
            .prefer_hardware_accelerated(None)
            .with_depth_size(0)
            .with_stencil_size(0)
            .with_transparency(false);

        let (mut window, gl_config) = glutin_winit::DisplayBuilder::new()
            .with_preference(glutin_winit::ApiPreference::FallbackEgl)
            .with_window_attributes(Some(win_attrs.clone()))
            .build(event_loop, template, |mut configs| {
                configs
                    .next()
                    .expect("failed to find a matching OpenGL configuration")
            })
            .expect("failed to create OpenGL display");

        let gl_display = gl_config.display();
        let raw_window_handle = window
            .as_ref()
            .and_then(|w| w.window_handle().ok())
            .map(|h| h.as_raw());
        let ctx_attrs = ContextAttributesBuilder::new().build(raw_window_handle);
        let fallback_attrs = ContextAttributesBuilder::new()
            .with_context_api(ContextApi::Gles(None))
            .build(raw_window_handle);

        let not_current = gl_display
            .create_context(&gl_config, &ctx_attrs)
            .or_else(|_| gl_display.create_context(&gl_config, &fallback_attrs))
            .expect("failed to create OpenGL/GLES context");

        let window = window.take().unwrap_or_else(|| {
            glutin_winit::finalize_window(event_loop, win_attrs, &gl_config)
                .expect("failed to finalize window")
        });

        let (w, h): (u32, u32) = window.inner_size().into();
        let width = NonZeroU32::new(w).unwrap_or(NonZeroU32::MIN);
        let height = NonZeroU32::new(h).unwrap_or(NonZeroU32::MIN);
        let surf_attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            window
                .window_handle()
                .expect("failed to get window handle")
                .as_raw(),
            width,
            height,
        );
        let gl_surface = gl_display
            .create_window_surface(&gl_config, &surf_attrs)
            .expect("failed to create window surface");
        let gl_context = not_current
            .make_current(&gl_surface)
            .expect("failed to make OpenGL context current");

        // Avoid blocking the Wayland event loop in eglSwapBuffers when hidden on another workspace.
        let _ = gl_surface.set_swap_interval(&gl_context, SwapInterval::DontWait);

        Self {
            gl_context,
            gl_surface,
            gl_display,
            window,
        }
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            return;
        }
        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            self.gl_surface.resize(&self.gl_context, w, h);
        }
    }

    fn swap_buffers(&self) {
        let _ = self.gl_surface.swap_buffers(&self.gl_context);
    }

    fn get_proc_address(&self, addr: &std::ffi::CStr) -> *const std::ffi::c_void {
        self.gl_display.get_proc_address(addr)
    }
}

struct TryApp {
    paths: TryPaths,
    args: GuiArgs,
    proxy: EventLoopProxy<AppEvent>,
    gl_window: Option<GlutinWindowContext>,
    gl: Option<Arc<glow::Context>>,
    egui_glow: Option<egui_glow::EguiGlow>,
    capture: Option<KeyboardCapture>,
    win_hook_rx: Option<Receiver<(u32, bool)>>,
    win_hook_tx: Option<Sender<(u32, bool)>>,
    repaint_delay: Duration,

    // Background messaging
    bg_tx: Sender<BgMessage>,
    bg_rx: Receiver<BgMessage>,
    download_cancel: Arc<AtomicBool>,

    // Host status & settings
    screen: Screen,
    prev_screen: Screen,
    qemu_ready: bool,
    ovmf_ready: bool,
    install_plan: Option<InstallPlan>,
    tracked_removal: Option<InstallPlan>,
    accel: HostAccelStatus,
    audio_backend: String,
    cached_iso_name: Option<String>,
    cached_iso_size: Option<String>,
    cached_iso_path: Option<PathBuf>,
    reclaimable_bytes: u64,
    latest_release: Option<IsoRelease>,
    keyboard: String,
    ram_mb: u32,
    cpus: u32,
    resolution_pref: String,
    kanso_key_alias: bool,
    start_fullscreen: bool,
    local_iso_override: String,
    show_settings_modal: bool,
    show_uninstall_modal: bool,
    remove_deps_checked: bool,
    show_install_cmd: bool,

    // Job progress & errors
    job_phase: String,
    job_message: String,
    job_percent: Option<u8>,
    job_bytes_done: u64,
    job_bytes_total: Option<u64>,
    job_speed_bps: Option<u64>,
    job_eta_secs: Option<u64>,
    error_message: Option<String>,
    error_copy_cmd: Option<String>,

    // Active VM & RFB state
    qemu_session: Option<QemuManagedSession>,
    active_iso_path: Option<PathBuf>,
    rfb: Option<RfbClient>,
    fb_texture: Option<TextureHandle>,
    fb_size: (u16, u16),
    window_inner_size: PhysicalSize<u32>,
    window_scale_factor: f64,
    canvas_rect: Rect,
    boot_console_btn_rect: Option<Rect>,
    pointer_pos: Pos2,
    pointer_buttons: u8,
    pointer_in_canvas: bool,
    pressed_guest_keys: HashSet<u32>,
    super_held: bool,
    other_key_while_super: bool,
    grab_super_enabled: bool,
    user_paused_grab: bool,
    window_focused: bool,
    window_occluded: bool,
    pointer_over_hud: bool,
    is_fullscreen: bool,
    pending_fullscreen: Option<bool>,
    pending_resolution_restart: Option<String>,
    hud_reveal: f32,
    session_started_at: Option<Instant>,
    last_session_duration: Duration,
    boot_stage: BootStage,
    boot_curtain_alpha: f32,
    boot_curtain_dismissed: bool,
    boot_started_at: Option<Instant>,
    pending_resize: Option<((u16, u16), Instant)>,
    last_sent_resize: Option<(u16, u16)>,
    auto_launched: bool,

    // Interactive Tour, popovers & toast
    show_tour: bool,
    show_options: bool,
    any_overlay_open: bool,
    popover_rect: Option<Rect>,
    options_btn_rect: Option<Rect>,
    shortcuts_btn_rect: Option<Rect>,
    tour_completed: HashSet<&'static str>,
    toast: Option<(String, Instant)>,
}

impl TryApp {
    fn new(paths: TryPaths, args: GuiArgs, proxy: EventLoopProxy<AppEvent>) -> Self {
        let (bg_tx, bg_rx) = mpsc::channel::<BgMessage>();
        let (hook_tx, hook_rx) = mpsc::channel::<(u32, bool)>();
        let saved = TryState::load(&paths);
        let keyboard = effective_keyboard(&paths, args.keyboard.as_deref());
        let ram_mb = args
            .ram_mb
            .or(saved.preferred_ram_mb)
            .unwrap_or_else(|| recommended_try_ram_mb(host_ram_mb()));
        let cpus = args
            .cpus
            .or(saved.preferred_cpus)
            .unwrap_or_else(|| recommended_try_cpus(host_cpus()));
        let resolution_pref = args
            .resolution
            .clone()
            .or(saved.preferred_resolution)
            .unwrap_or_else(|| "auto".to_string());
        let kanso_key_alias = saved.kanso_key_alias.unwrap_or(false);
        // Always start with the floating shortcuts popover collapsed so it never obscures boot.
        let show_tour = false;
        let local_iso_override = args
            .iso
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();

        let mut app = Self {
            paths,
            args: args.clone(),
            proxy,
            gl_window: None,
            gl: None,
            egui_glow: None,
            capture: None,
            win_hook_rx: Some(hook_rx),
            win_hook_tx: Some(hook_tx),
            repaint_delay: Duration::MAX,
            bg_tx,
            bg_rx,
            download_cancel: Arc::new(AtomicBool::new(false)),
            screen: Screen::Welcome,
            prev_screen: Screen::Welcome,
            qemu_ready: false,
            ovmf_ready: false,
            install_plan: None,
            tracked_removal: None,
            accel: check_host_accel(),
            audio_backend: "none".into(),
            cached_iso_name: None,
            cached_iso_size: None,
            cached_iso_path: None,
            reclaimable_bytes: 0,
            latest_release: None,
            keyboard,
            ram_mb,
            cpus,
            resolution_pref,
            kanso_key_alias,
            start_fullscreen: args.fullscreen,
            local_iso_override,
            show_settings_modal: false,
            show_uninstall_modal: false,
            remove_deps_checked: false,
            show_install_cmd: false,
            job_phase: String::new(),
            job_message: String::new(),
            job_percent: None,
            job_bytes_done: 0,
            job_bytes_total: None,
            job_speed_bps: None,
            job_eta_secs: None,
            error_message: None,
            error_copy_cmd: None,
            qemu_session: None,
            active_iso_path: None,
            rfb: None,
            fb_texture: None,
            fb_size: (0, 0),
            window_inner_size: PhysicalSize::new(1220, 780),
            window_scale_factor: 1.0,
            canvas_rect: Rect::NOTHING,
            boot_console_btn_rect: None,
            pointer_pos: Pos2::ZERO,
            pointer_buttons: 0,
            pointer_in_canvas: false,
            pressed_guest_keys: HashSet::new(),
            super_held: false,
            other_key_while_super: false,
            grab_super_enabled: true,
            user_paused_grab: false,
            window_focused: true,
            window_occluded: false,
            pointer_over_hud: false,
            is_fullscreen: false,
            pending_fullscreen: None,
            pending_resolution_restart: None,
            hud_reveal: 1.0,
            session_started_at: None,
            last_session_duration: Duration::ZERO,
            boot_stage: BootStage::Connecting,
            boot_curtain_alpha: 1.0,
            boot_curtain_dismissed: false,
            boot_started_at: None,
            pending_resize: None,
            last_sent_resize: None,
            auto_launched: false,
            show_tour,
            show_options: false,
            any_overlay_open: false,
            popover_rect: None,
            options_btn_rect: None,
            shortcuts_btn_rect: None,
            tour_completed: HashSet::new(),
            toast: None,
        };
        app.refresh_host_status();
        app.screen = if app.qemu_ready && app.ovmf_ready {
            Screen::Welcome
        } else {
            Screen::Setup
        };
        app.spawn_release_fetch();
        app
    }

    fn refresh_host_status(&mut self) {
        self.qemu_ready = find_qemu_tool("qemu-system-x86_64").is_some();
        self.ovmf_ready = find_ovmf_pair().is_some();
        self.install_plan = if self.qemu_ready && self.ovmf_ready {
            None
        } else {
            detect_missing_tools_install_plan(true)
        };
        let saved = TryState::load(&self.paths);
        self.tracked_removal = detect_tracked_tool_removal_plan(&saved);
        self.accel = check_host_accel();
        self.audio_backend = if self.qemu_ready {
            detect_qemu_audio_backend()
        } else {
            "none".into()
        };
        let isos = discover_isos(&self.paths);
        if let Some(first) = isos.first() {
            self.cached_iso_name = Some(first.file_name.clone());
            self.cached_iso_size = Some(format_bytes(first.size_bytes));
            self.cached_iso_path = Some(first.path.clone());
        } else {
            self.cached_iso_name = None;
            self.cached_iso_size = None;
            self.cached_iso_path = None;
        }
        self.reclaimable_bytes = reclaimable_bytes(&self.paths);
    }

    fn save_prefs(&self) {
        let mut st = TryState::load(&self.paths);
        st.keyboard = Some(self.keyboard.clone());
        st.kanso_key_alias = Some(self.kanso_key_alias);
        st.preferred_ram_mb = Some(self.ram_mb);
        st.preferred_cpus = Some(self.cpus);
        st.preferred_resolution = Some(self.resolution_pref.clone());
        st.show_tour = Some(self.show_tour);
        let _ = st.save(&self.paths);
    }

    fn push_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn spawn_release_fetch(&self) {
        let tx = self.bg_tx.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let rel = resolve_latest_iso_release().ok();
            let _ = tx.send(BgMessage::ReleaseResolved(rel));
            let _ = proxy.send_event(AppEvent::Wake);
        });
    }

    fn update_available(&self) -> Option<&IsoRelease> {
        let rel = self.latest_release.as_ref()?;
        let cached = self.cached_iso_name.as_deref()?;
        if !cached.eq_ignore_ascii_case(&rel.file_name) {
            Some(rel)
        } else {
            None
        }
    }

    fn start_install_tools(&mut self) {
        let Some(plan) = self.install_plan.clone() else {
            return;
        };
        self.prev_screen = Screen::Setup;
        self.screen = Screen::Installing;
        self.job_phase = "installing".into();
        self.job_message = format!("Installing QEMU via {}...", plan.label);
        self.job_percent = None;

        let tx = self.bg_tx.clone();
        let proxy = self.proxy.clone();
        let paths = self.paths.clone();
        thread::spawn(move || {
            let before = ToolSnapshot::capture();
            let (prog, cmd_args) = gui_install_command(&plan);
            let res = match Command::new(&prog)
                .args(&cmd_args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                    let out_h = child.stdout.take().map(|out| {
                        let tx_o = tx.clone();
                        let px_o = proxy.clone();
                        thread::spawn(move || {
                            read_lines_streaming(out, |line| {
                                if let Some((msg, pct)) = parse_installer_progress_line(line) {
                                    let _ = tx_o.send(BgMessage::InstallProgress {
                                        message: msg,
                                        percent: pct,
                                    });
                                    let _ = px_o.send_event(AppEvent::Wake);
                                }
                            });
                        })
                    });
                    let err_h = child.stderr.take().map(|err| {
                        let tx_e = tx.clone();
                        let px_e = proxy.clone();
                        let lines = Arc::clone(&stderr_lines);
                        thread::spawn(move || {
                            read_lines_streaming(err, |line| {
                                if let Some((msg, pct)) = parse_installer_progress_line(line) {
                                    if let Ok(mut buf) = lines.lock() {
                                        if buf.len() >= 12 {
                                            buf.remove(0);
                                        }
                                        buf.push(msg.clone());
                                    }
                                    let _ = tx_e.send(BgMessage::InstallProgress {
                                        message: msg,
                                        percent: pct,
                                    });
                                    let _ = px_e.send_event(AppEvent::Wake);
                                }
                            });
                        })
                    });
                    let status = child.wait();
                    if let Some(h) = out_h {
                        let _ = h.join();
                    }
                    if let Some(h) = err_h {
                        let _ = h.join();
                    }
                    match status {
                        Ok(st) if st.success() => {
                            let _ = record_installed_tools(&paths, before);
                            if find_qemu_tool("qemu-system-x86_64").is_some()
                                && find_ovmf_pair().is_some()
                            {
                                Ok(())
                            } else {
                                Err("Installation finished, but QEMU or UEFI firmware was not detected yet. Try restarting kanso-try.".into())
                            }
                        }
                        Ok(st) => {
                            let tail = stderr_lines
                                .lock()
                                .map(|b| b.join("\n"))
                                .unwrap_or_default();
                            if st.code() == Some(126) || st.code() == Some(127) {
                                Err(format_installer_error("authentication dismissed", &plan))
                            } else {
                                Err(format_installer_error(&tail, &plan))
                            }
                        }
                        Err(e) => Err(format!(
                            "Could not wait for installer ({e}). Run manually:\n{}",
                            plan.display_command
                        )),
                    }
                }
                Err(e) => Err(format!(
                    "Could not start installer ({e}). Run manually:\n{}",
                    plan.display_command
                )),
            };
            let _ = tx.send(BgMessage::InstallFinished(res));
            let _ = proxy.send_event(AppEvent::Wake);
        });
    }

    fn start_launch(&mut self, force_download_release: Option<IsoRelease>) {
        self.save_prefs();
        if force_download_release.is_none() {
            if !self.local_iso_override.trim().is_empty() {
                let p = PathBuf::from(self.local_iso_override.trim());
                if !p.is_file() {
                    self.show_error(format!("Local ISO file not found: {}", p.display()), None);
                    return;
                }
                self.boot_iso(p);
                return;
            }
            if let Some(existing) = self.cached_iso_path.clone().filter(|p| p.is_file()) {
                self.boot_iso(existing);
                return;
            }
        }

        // Download latest official ISO (or update release)
        self.prev_screen = Screen::Welcome;
        self.screen = Screen::Downloading;
        self.download_cancel = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&self.download_cancel);
        self.job_phase = "checking".into();
        self.job_message = "Preparing Kanso OS download...".into();
        self.job_percent = None;
        self.job_bytes_done = 0;
        self.job_bytes_total = None;
        self.job_speed_bps = None;
        self.job_eta_secs = None;

        let iso_dir = self.paths.iso_dir();
        let cached_rel = force_download_release.or_else(|| self.latest_release.clone());
        let tx = self.bg_tx.clone();
        let proxy = self.proxy.clone();

        thread::spawn(move || {
            let release = match cached_rel {
                Some(r) => r,
                None => match resolve_latest_iso_release() {
                    Ok(r) => r,
                    Err(err) => {
                        let _ =
                            tx.send(BgMessage::DownloadFinished(Err(format!("{err:#}")), false));
                        let _ = proxy.send_event(AppEvent::Wake);
                        return;
                    }
                },
            };

            let started = Instant::now();
            let res = download_iso_release_with_progress_cancellable(
                &iso_dir,
                &release,
                &cancel,
                |prog: DownloadProgress| {
                    let elapsed = started.elapsed().as_secs_f64();
                    let speed_bps =
                        if prog.phase == "downloading" && elapsed >= 0.8 && prog.bytes_done > 0 {
                            Some((prog.bytes_done as f64 / elapsed) as u64)
                        } else {
                            None
                        };
                    let eta_secs = match (prog.bytes_total, speed_bps) {
                        (Some(total), Some(spd)) => total
                            .checked_sub(prog.bytes_done)
                            .filter(|&rem| rem > 0)
                            .and_then(|rem| rem.checked_div(spd)),
                        _ => None,
                    };
                    let _ = tx.send(BgMessage::DownloadProgress {
                        phase: prog.phase,
                        message: prog.message,
                        bytes_done: prog.bytes_done,
                        bytes_total: prog.bytes_total,
                        speed_bps,
                        eta_secs,
                    });
                    let _ = proxy.send_event(AppEvent::Wake);
                },
            );
            match res {
                Ok(path) => {
                    let _ = tx.send(BgMessage::DownloadFinished(Ok(path), false));
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let cancelled = msg.contains(DOWNLOAD_CANCELLED_MSG);
                    let _ = tx.send(BgMessage::DownloadFinished(Err(msg), cancelled));
                }
            }
            let _ = proxy.send_event(AppEvent::Wake);
        });
    }

    fn boot_iso(&mut self, iso_path: PathBuf) {
        self.stop_active_session(false);
        let computed_auto;
        let res_str = if self.resolution_pref == "auto" {
            let sz = self
                .gl_window
                .as_ref()
                .map(|glw| glw.window.inner_size())
                .unwrap_or(self.window_inner_size);
            let scale = self
                .gl_window
                .as_ref()
                .map(|glw| glw.window.scale_factor())
                .unwrap_or(self.window_scale_factor);
            if sz.width > 0 && sz.height > 0 {
                let hud_px = if self.start_fullscreen || self.is_fullscreen {
                    0
                } else {
                    (42.0 * scale).round() as u32
                };
                let w = sz.width.clamp(800, 3840) & !1;
                let h = sz.height.saturating_sub(hud_px).clamp(600, 2160) & !1;
                computed_auto = Some(format!("{w}x{h}"));
            } else {
                computed_auto = None;
            }
            computed_auto.as_deref().unwrap_or(DEFAULT_RESOLUTION)
        } else {
            self.resolution_pref.as_str()
        };

        let session = match spawn_managed_live_session(
            &iso_path,
            &self.paths.cache_dir,
            &self.keyboard,
            self.ram_mb,
            self.cpus,
            res_str,
        ) {
            Ok(s) => s,
            Err(err) => {
                self.show_error(format!("Could not start Kanso OS Live: {err:#}"), None);
                return;
            }
        };

        let vnc_port = session.vnc_port;
        let proxy = self.proxy.clone();
        let client = RfbClient::connect(
            vnc_port,
            Arc::new(move || {
                let _ = proxy.send_event(AppEvent::Wake);
            }),
        );

        self.qemu_session = Some(session);
        self.active_iso_path = Some(iso_path);
        self.rfb = Some(client);
        self.fb_texture = None;
        self.fb_size = (0, 0);
        self.last_sent_resize = None;
        self.pending_resize = None;
        self.pressed_guest_keys.clear();
        self.super_held = false;
        self.other_key_while_super = false;
        self.user_paused_grab = false;
        self.pointer_over_hud = false;
        self.pending_resolution_restart = None;
        self.show_tour = false;
        self.show_options = false;
        self.any_overlay_open = false;
        self.popover_rect = None;
        self.boot_console_btn_rect = None;
        self.options_btn_rect = None;
        self.shortcuts_btn_rect = None;
        self.boot_stage = BootStage::Connecting;
        self.boot_curtain_alpha = 1.0;
        self.boot_curtain_dismissed = false;
        self.boot_started_at = Some(Instant::now());
        self.session_started_at = Some(Instant::now());
        self.screen = Screen::Running;

        if self.start_fullscreen {
            self.set_fullscreen(true);
        }
        self.sync_capture();
    }

    fn stop_active_session(&mut self, go_wrapup: bool) {
        self.release_all_guest_keys();
        self.show_tour = false;
        self.show_options = false;
        self.any_overlay_open = false;
        self.popover_rect = None;
        self.set_capture(false);
        if let Some(ref mut rfb) = self.rfb.take() {
            rfb.close();
        }
        if let Some(ref mut qemu) = self.qemu_session.take() {
            qemu.shutdown_gracefully(Duration::from_millis(2200));
        }
        if let Some(started) = self.session_started_at.take() {
            self.last_session_duration = started.elapsed();
        }
        if self.is_fullscreen {
            self.set_fullscreen(false);
        }
        if let Some(ref glw) = self.gl_window {
            glw.window.set_cursor_visible(true);
        }
        self.refresh_host_status();
        if go_wrapup {
            self.screen = Screen::WrapUp;
        }
    }

    fn start_uninstall(&mut self) {
        self.show_uninstall_modal = false;
        self.prev_screen = self.screen;
        self.screen = Screen::Uninstalling;
        self.job_message = "Removing Kanso Try files...".into();

        let paths = self.paths.clone();
        let rm_deps = self.remove_deps_checked;
        let tx = self.bg_tx.clone();
        let proxy = self.proxy.clone();
        thread::spawn(move || {
            let args = TryUninstallArgs {
                yes: true,
                dry_run: false,
                keep_iso: false,
                remove_iso: true,
                keep_deps: !rm_deps,
                remove_deps: rm_deps,
                save_log: None,
            };
            let res = uninstall_with_paths(&paths, &args, true, false, true)
                .map(|_| ())
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(BgMessage::UninstallFinished(res));
            let _ = proxy.send_event(AppEvent::Wake);
        });
    }

    fn show_error(&mut self, msg: String, copy_cmd: Option<String>) {
        self.error_message = Some(msg);
        self.error_copy_cmd = copy_cmd;
        self.screen = Screen::Error;
    }

    fn set_capture(&mut self, active: bool) {
        if !active {
            self.release_all_guest_keys();
        }
        if let Some(ref mut cap) = self.capture {
            cap.set_active(active);
        }
    }

    fn sync_capture(&mut self) {
        let should_capture = self.screen == Screen::Running
            && self.window_focused
            && self.grab_super_enabled
            && !self.user_paused_grab
            && !self.any_overlay_open
            && !self.pointer_over_hud;
        self.set_capture(should_capture);
    }

    fn is_captured(&self) -> bool {
        self.capture.as_ref().is_some_and(|c| c.is_active())
    }

    fn set_fullscreen(&mut self, on: bool) {
        self.is_fullscreen = on;
        if let Some(ref glw) = self.gl_window {
            if on {
                glw.window
                    .set_fullscreen(Some(Fullscreen::Borderless(glw.window.current_monitor())));
            } else {
                glw.window.set_fullscreen(None);
            }
            self.pending_fullscreen = None;
        } else {
            // Defer until draw_frame restores self.gl_window.
            self.pending_fullscreen = Some(on);
        }
        self.hud_reveal = if on { 0.0 } else { 1.0 };
    }

    fn release_all_guest_keys(&mut self) {
        if let Some(ref rfb) = self.rfb {
            let held: Vec<u32> = self.pressed_guest_keys.drain().collect();
            for code in held {
                rfb.send(RfbCommand::Key {
                    xt_code: code,
                    keysym: rfb::xt_to_fallback_keysym(code),
                    down: false,
                });
            }
        } else {
            self.pressed_guest_keys.clear();
        }
        self.super_held = false;
        self.other_key_while_super = false;
    }

    fn send_guest_key(&mut self, xt_code: u32, down: bool) {
        if down {
            self.pressed_guest_keys.insert(xt_code);
        } else {
            self.pressed_guest_keys.remove(&xt_code);
        }
        if let Some(ref rfb) = self.rfb {
            rfb.send(RfbCommand::Key {
                xt_code,
                keysym: rfb::xt_to_fallback_keysym(xt_code),
                down,
            });
        }
        // Automatically check off guided tour missions as the user tries shortcuts naturally!
        if xt_code == xt::SUPER_L || xt_code == xt::SUPER_R {
            if down {
                self.super_held = true;
                self.other_key_while_super = false;
            } else {
                if self.super_held && !self.other_key_while_super {
                    self.tour_completed.insert("launcher");
                }
                self.super_held = false;
                self.other_key_while_super = false;
            }
        } else if down && self.super_held {
            self.other_key_while_super = true;
            match xt_code {
                xt::KEY_S => {
                    self.tour_completed.insert("themes");
                }
                xt::ENTER => {
                    self.tour_completed.insert("terminal");
                }
                xt::COMMA => {
                    self.tour_completed.insert("settings");
                }
                xt::DIGIT_2 => {
                    self.tour_completed.insert("workspace");
                }
                xt::KEY_P => {
                    self.tour_completed.insert("palette");
                }
                _ => {}
            }
        }
    }

    fn trigger_tour_mission(&mut self, mission: &TourMission) {
        if let Some(ref rfb) = self.rfb {
            rfb.send(RfbCommand::KeyCombo(mission.combo.to_vec()));
            self.tour_completed.insert(mission.id);
            self.push_toast(format!(
                "Sent {} ({})",
                localize_shortcut(mission.keys_label),
                mission.title
            ));
        }
    }

    fn take_screenshot(&mut self) {
        let Some(ref rfb) = self.rfb else {
            return;
        };
        let Some((w, h, rgba)) = rfb.screenshot_rgba() else {
            self.push_toast("Waiting for Kanso OS frame...");
            return;
        };
        let dir = dirs::picture_dir()
            .or_else(dirs::desktop_dir)
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let out_path = dir.join(format!("kanso-os-try-{ts}.png"));
        match write_rgba_png(&out_path, w, h, &rgba) {
            Ok(()) => self.push_toast(format!("Saved screenshot to {}", out_path.display())),
            Err(e) => self.push_toast(format!("Screenshot failed: {e}")),
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        // Forward Windows LL hook events (VK_LWIN / VK_RWIN) straight to guest.
        if let Some(ref rx) = self.win_hook_rx {
            let mut hook_events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                hook_events.push(ev);
            }
            for (xt_code, down) in hook_events {
                self.send_guest_key(xt_code, down);
            }
        }

        while let Ok(msg) = self.bg_rx.try_recv() {
            match msg {
                BgMessage::ReleaseResolved(rel) => {
                    self.latest_release = rel;
                }
                BgMessage::InstallProgress { message, percent } => {
                    self.job_message = message;
                    if let Some(p) = percent {
                        self.job_percent = Some(p);
                    }
                }
                BgMessage::InstallFinished(Ok(())) => {
                    self.refresh_host_status();
                    self.screen = Screen::Welcome;
                    self.push_toast("QEMU is ready — click Launch to try Kanso OS!");
                }
                BgMessage::InstallFinished(Err(err)) => {
                    let cmd = self
                        .install_plan
                        .as_ref()
                        .map(|p| p.display_command.clone());
                    self.show_error(err, cmd);
                }
                BgMessage::DownloadProgress {
                    phase,
                    message,
                    bytes_done,
                    bytes_total,
                    speed_bps,
                    eta_secs,
                } => {
                    self.job_phase = phase;
                    self.job_message = message;
                    self.job_bytes_done = bytes_done;
                    self.job_bytes_total = bytes_total;
                    self.job_speed_bps = speed_bps;
                    self.job_eta_secs = eta_secs;
                    self.job_percent = bytes_total.and_then(|t| {
                        bytes_done
                            .saturating_mul(100)
                            .checked_div(t)
                            .map(|p| p.min(100) as u8)
                    });
                }
                BgMessage::DownloadFinished(Ok(path), _) => {
                    self.refresh_host_status();
                    self.boot_iso(path);
                }
                BgMessage::DownloadFinished(Err(msg), cancelled) => {
                    if cancelled {
                        self.screen = Screen::Welcome;
                        self.push_toast("Download paused — progress is saved for next time.");
                    } else {
                        self.show_error(msg, None);
                    }
                }
                BgMessage::UninstallFinished(Ok(())) => {
                    self.screen = Screen::Uninstalled;
                }
                BgMessage::UninstallFinished(Err(err)) => {
                    self.show_error(format!("Uninstall failed: {err}"), None);
                }
            }
        }

        // Poll QEMU process health while running.
        if self.screen == Screen::Running {
            let exited_status = self
                .qemu_session
                .as_mut()
                .and_then(|q| q.try_wait().ok().flatten());
            if let Some(status) = exited_status {
                let stderr = self
                    .qemu_session
                    .as_ref()
                    .map(QemuManagedSession::stderr_summary)
                    .unwrap_or_default();
                let clean = status.success()
                    || self
                        .session_started_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(8));
                self.stop_active_session(clean);
                if !clean {
                    let detail = if stderr.trim().is_empty() {
                        format!("QEMU exited early (status {:?}).", status.code())
                    } else {
                        format!("QEMU exited early:\n{}", stderr.trim())
                    };
                    self.show_error(detail, None);
                }
                return;
            }

            // Drain RFB updates & apply incremental partial texture uploads.
            let updates = self
                .rfb
                .as_ref()
                .map(RfbClient::drain_updates)
                .unwrap_or_default();
            for upd in updates {
                match upd {
                    RfbUpdate::Resized {
                        width,
                        height,
                        rgba,
                    } => {
                        self.fb_size = (width, height);
                        let img = ColorImage::from_rgba_unmultiplied(
                            [usize::from(width), usize::from(height)],
                            &rgba,
                        );
                        self.fb_texture =
                            Some(ctx.load_texture("kanso_live_fb", img, TextureOptions::LINEAR));
                    }
                    RfbUpdate::Dirty(rects) => {
                        if let Some(ref mut tex) = self.fb_texture {
                            for r in rects {
                                if r.width == 0 || r.height == 0 {
                                    continue;
                                }
                                let sub = ColorImage::from_rgba_unmultiplied(
                                    [usize::from(r.width), usize::from(r.height)],
                                    &r.rgba,
                                );
                                tex.set_partial(
                                    [usize::from(r.x), usize::from(r.y)],
                                    sub,
                                    TextureOptions::LINEAR,
                                );
                            }
                        }
                    }
                    RfbUpdate::Cursor(_) => {
                        // Cursor is composited by QEMU inside the framebuffer (RichCursor not negotiated).
                    }
                    RfbUpdate::BootStageChanged(stage) => {
                        self.boot_stage = stage;
                    }
                    RfbUpdate::ServerClipboard(text) => {
                        let _ = copy_to_clipboard(&text);
                    }
                    RfbUpdate::Disconnected(_reason) => {
                        // QEMU exit check above handles clean wrap-up vs early crash.
                    }
                }
            }

            // 45s safety fade-out for boot curtain even if color detection stayed conservative.
            if !self.boot_curtain_dismissed
                && self.boot_stage != BootStage::Ready
                && self
                    .boot_started_at
                    .is_some_and(|t| t.elapsed() >= Duration::from_secs(45))
            {
                self.boot_stage = BootStage::Ready;
            }

            // Debounced dynamic SetDesktopSize for Auto-fit mode.
            if let Some((target, when)) = self.pending_resize {
                if Instant::now() >= when {
                    self.pending_resize = None;
                    if self.last_sent_resize != Some(target) {
                        self.last_sent_resize = Some(target);
                        if let Some(ref rfb) = self.rfb {
                            if rfb.supports_ext_resize() {
                                rfb.send(RfbCommand::SetDesktopSize {
                                    width: target.0,
                                    height: target.1,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn schedule_autofit_resize(&mut self, target_px: Vec2, ppp: f32) {
        if self.resolution_pref != "auto"
            || !self.rfb.as_ref().is_some_and(|r| r.supports_ext_resize())
        {
            return;
        }
        let w = ((target_px.x * ppp).round() as u32).clamp(640, 3840) & !1;
        let h = ((target_px.y * ppp).round() as u32).clamp(480, 2160) & !1;
        let candidate = (w as u16, h as u16);
        let cur_diff_w = candidate.0.abs_diff(self.fb_size.0);
        let cur_diff_h = candidate.1.abs_diff(self.fb_size.1);
        if (cur_diff_w > 16 || cur_diff_h > 16) && self.last_sent_resize != Some(candidate) {
            let needs_update = self
                .pending_resize
                .is_none_or(|(prev, _)| prev != candidate);
            if needs_update {
                self.pending_resize =
                    Some((candidate, Instant::now() + Duration::from_millis(350)));
            }
        }
    }

    fn render_ui(&mut self, ctx: &egui::Context, event_loop: &ActiveEventLoop) {
        self.poll_background(ctx);

        if self.args.auto_launch && !self.auto_launched {
            self.auto_launched = true;
            if self.qemu_ready && self.ovmf_ready {
                self.start_launch(None);
            }
        }

        // Smooth fade-out of boot curtain.
        let dt = ctx.input(|i| i.stable_dt).min(0.05);
        if self.screen == Screen::Running {
            let should_hide = self.boot_curtain_dismissed || self.boot_stage == BootStage::Ready;
            if should_hide && self.boot_curtain_alpha > 0.0 {
                self.boot_curtain_alpha = (self.boot_curtain_alpha - dt / 0.45).max(0.0);
                ctx.request_repaint();
            } else if !should_hide {
                ctx.request_repaint_after(Duration::from_millis(32));
            }
        }

        // Auto-expire toast notifications.
        if let Some((_, shown_at)) = self.toast {
            if shown_at.elapsed() >= Duration::from_secs(3) {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
        }

        match self.screen {
            Screen::Setup => self.ui_setup(ctx),
            Screen::Welcome => self.ui_welcome(ctx),
            Screen::Installing => self.ui_installing(ctx),
            Screen::Downloading => self.ui_downloading(ctx),
            Screen::Running => self.ui_running(ctx),
            Screen::WrapUp => self.ui_wrapup(ctx, event_loop),
            Screen::Uninstalling => self.ui_uninstalling(ctx),
            Screen::Uninstalled => self.ui_uninstalled(ctx, event_loop),
            Screen::Error => self.ui_error(ctx),
        }

        if self.show_settings_modal {
            self.ui_settings_modal(ctx);
        }
        if self.show_uninstall_modal {
            self.ui_uninstall_modal(ctx);
        }
        if self.pending_resolution_restart.is_some() {
            self.ui_resolution_restart_modal(ctx);
        }
        self.ui_toast(ctx);
    }

    fn ui_setup(&mut self, ctx: &egui::Context) {
        let plan = self.install_plan.clone();
        let mut click_install = false;
        let mut click_check = false;
        let mut click_uninstall = false;

        ui_centered_card(ctx, 490.0, |ui| {
            ui_logo_header(
                ui,
                "One quick step",
                "Kanso Try uses QEMU to run Kanso OS live in memory without changing anything on your PC.",
                None,
            );
            ui.add_space(22.0);
            if let Some(ref p) = plan {
                if primary_button(
                    ui,
                    &format!("Install QEMU ({})", p.label),
                    ui.available_width(),
                ) {
                    click_install = true;
                }
                ui.add_space(10.0);
                ui.checkbox(&mut self.show_install_cmd, "Show install command");
                if self.show_install_cmd {
                    egui::Frame::NONE
                        .fill(palette::BG_BASE)
                        .stroke(Stroke::new(1.0, palette::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(&p.display_command)
                                    .monospace()
                                    .size(11.5)
                                    .color(palette::TEXT_MUTED),
                            );
                        });
                }
            } else {
                egui::Frame::NONE
                    .fill(palette::AMBER_BG)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(
                                "Install QEMU and UEFI firmware (OVMF), then click Check again.",
                            )
                            .size(13.0)
                            .color(palette::AMBER),
                        );
                    });
                ui.add_space(12.0);
                if primary_button(ui, "Check again", ui.available_width()) {
                    click_check = true;
                }
            }

            ui.add_space(18.0);
            ui.vertical_centered(|ui| {
                if ui
                    .link(
                        RichText::new("Uninstall Kanso Try")
                            .size(12.5)
                            .color(palette::TEXT_DIM),
                    )
                    .clicked()
                {
                    click_uninstall = true;
                }
            });
        });

        if click_install {
            self.start_install_tools();
        }
        if click_check {
            self.refresh_host_status();
            if self.qemu_ready && self.ovmf_ready {
                self.screen = Screen::Welcome;
            }
        }
        if click_uninstall {
            self.show_uninstall_modal = true;
        }
    }

    fn ui_welcome(&mut self, ctx: &egui::Context) {
        let mut launch_now = false;
        let mut update_rel: Option<IsoRelease> = None;
        let mut open_settings = false;
        let mut open_uninstall = false;
        let mut kb_changed = false;
        let mut run_whpx_fix = false;
        let mut copy_fix: Option<String> = None;

        let update_available = self.update_available().cloned();
        let ver_badge = self
            .latest_release
            .as_ref()
            .map(|r| format!("v{}", r.version))
            .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));

        ui_centered_card(ctx, 560.0, |ui| {
            ui_logo_header(
                ui,
                "Try Kanso OS",
                "Experience the full Kanso OS desktop live in memory — zero changes to your PC.",
                Some(&ver_badge),
            );
            ui.add_space(20.0);

            // Status bar
            egui::Frame::NONE
                .fill(palette::BG_BASE)
                .stroke(Stroke::new(1.0, palette::BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_height(26.0);
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let iso_text = if let Some(ref sz) = self.cached_iso_size {
                            format!("ISO ready - {sz}")
                        } else if let Some(ref rel) = self.latest_release {
                            rel.size_label
                                .as_deref()
                                .map(|s| format!("Downloads {s} once"))
                                .unwrap_or_else(|| "Downloads once".into())
                        } else {
                            "Downloads latest ISO once".into()
                        };
                        ui.label(
                            RichText::new(iso_text)
                                .size(12.0)
                                .color(palette::TEXT_PRIMARY),
                        );

                        ui.label(RichText::new("|").size(12.0).color(palette::BORDER_STRONG));

                        let (speed_label, speed_color) = if self.accel.available {
                            (
                                format!("{} - Full speed", self.accel.backend.to_uppercase()),
                                palette::TEXT_MUTED,
                            )
                        } else {
                            (
                                format!("{} mode", self.accel.backend.to_uppercase()),
                                palette::AMBER,
                            )
                        };
                        ui.label(RichText::new(speed_label).size(12.0).color(speed_color));

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let kb_w = if self.keyboard.len() > 3 { 114.0 } else { 68.0 };
                            egui::ComboBox::from_id_salt("welcome_kb")
                                .width(kb_w)
                                .selected_text(self.keyboard.to_uppercase())
                                .show_ui(ui, |ui| {
                                    for (code, label) in SUPPORTED_KEYBOARDS {
                                        if ui
                                            .selectable_value(
                                                &mut self.keyboard,
                                                (*code).to_string(),
                                                *label,
                                            )
                                            .changed()
                                        {
                                            kb_changed = true;
                                        }
                                    }
                                });
                            ui.label(
                                RichText::new("Keyboard")
                                    .size(12.0)
                                    .color(palette::TEXT_DIM),
                            );
                        });
                    });
                });

            if let Some(ref rel) = update_available {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Newer Kanso OS v{} is available.", rel.version))
                            .size(12.5)
                            .color(palette::BLUE),
                    );
                    if ui
                        .small_button(format!("Update to v{}", rel.version))
                        .clicked()
                    {
                        update_rel = Some(rel.clone());
                    }
                });
            }

            if !self.accel.available {
                if let Some(ref msg) = self.accel.message {
                    ui.add_space(8.0);
                    egui::Frame::NONE
                        .fill(palette::AMBER_BG)
                        .stroke(Stroke::new(1.0, with_alpha(palette::AMBER, 0.35)))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).size(12.0).color(palette::AMBER));
                            if let Some(ref cmd) = self.accel.fix_command {
                                ui.add_space(6.0);
                                egui::Frame::NONE
                                    .fill(palette::BG_BASE)
                                    .stroke(Stroke::new(1.0, palette::BORDER))
                                    .corner_radius(CornerRadius::same(8))
                                    .inner_margin(egui::Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(
                                            RichText::new(cmd)
                                                .monospace()
                                                .size(11.0)
                                                .color(palette::TEXT_PRIMARY),
                                        );
                                    });
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    if ui.small_button("Copy").clicked() {
                                        copy_fix = Some(cmd.clone());
                                    }
                                    if cfg!(target_os = "windows")
                                        && ui.small_button("Enable WHPX").clicked()
                                    {
                                        run_whpx_fix = true;
                                    }
                                });
                            }
                        });
                }
            }

            ui.add_space(16.0);

            // 3 compact feature highlight cards with exact flush edge alignment
            let gap = 10.0;
            let total_w = ui.available_width();
            let card_w = ((total_w - 2.0 * gap) / 3.0).floor();
            let meta = host_meta_key();
            let theme_sub = format!("Switch with {meta} + S");
            let term_sub = format!("Terminal via {meta} + Enter");
            let cards = [
                ("Live Themes", theme_sub.as_str()),
                ("Tiling Desktop", term_sub.as_str()),
                ("Runs in Memory", "Zero changes to your PC"),
            ];
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (i, (title, sub)) in cards.iter().enumerate() {
                    let w = if i == 2 {
                        (total_w - 2.0 * (card_w + gap)).max(card_w)
                    } else {
                        card_w
                    };
                    let inner_w = (w - 26.0).max(40.0);
                    egui::Frame::NONE
                        .fill(palette::BG_BASE)
                        .stroke(Stroke::new(1.0, palette::BORDER))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            ui.vertical(|ui| {
                                ui.set_width(inner_w);
                                ui.label(
                                    RichText::new(*title)
                                        .size(12.5)
                                        .strong()
                                        .color(palette::TEXT_PRIMARY),
                                );
                                ui.add_space(2.0);
                                ui.label(RichText::new(*sub).size(11.0).color(palette::TEXT_MUTED));
                            });
                        });
                }
            });

            ui.add_space(20.0);

            let cta_label = if self.cached_iso_path.is_some() || !self.local_iso_override.is_empty()
            {
                "Launch Kanso OS Live"
            } else {
                "Download & Launch Kanso OS"
            };
            if primary_button(ui, cta_label, ui.available_width()) {
                launch_now = true;
            }

            ui.add_space(12.0);
            let un_label = if self.reclaimable_bytes > 0 {
                format!("Uninstall ({})", format_bytes(self.reclaimable_bytes))
            } else {
                "Uninstall Kanso Try".into()
            };
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.0),
                Layout::centered_and_justified(egui::Direction::LeftToRight),
                |ui| {
                    ui.horizontal(|ui| {
                        let gap = 10.0;
                        let s_galley = ui.painter().layout_no_wrap(
                            "Settings".into(),
                            FontId::proportional(12.5),
                            palette::TEXT_MUTED,
                        );
                        let d_galley = ui.painter().layout_no_wrap(
                            "-".into(),
                            FontId::proportional(12.5),
                            palette::TEXT_DIM,
                        );
                        let u_galley = ui.painter().layout_no_wrap(
                            un_label.clone(),
                            FontId::proportional(12.5),
                            palette::TEXT_MUTED,
                        );
                        let total_w =
                            s_galley.size().x + d_galley.size().x + u_galley.size().x + gap * 2.0;
                        let pad = ((ui.available_width() - total_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        ui.spacing_mut().item_spacing.x = gap;
                        if ui
                            .link(
                                RichText::new("Settings")
                                    .size(12.5)
                                    .color(palette::TEXT_MUTED),
                            )
                            .clicked()
                        {
                            open_settings = true;
                        }
                        ui.label(RichText::new("-").size(12.0).color(palette::TEXT_DIM));
                        if ui
                            .link(
                                RichText::new(un_label)
                                    .size(12.5)
                                    .color(palette::TEXT_MUTED),
                            )
                            .clicked()
                        {
                            open_uninstall = true;
                        }
                    });
                },
            );
        });

        if kb_changed {
            self.save_prefs();
        }
        if let Some(cmd) = copy_fix {
            if copy_to_clipboard(&cmd) {
                self.push_toast("Copied fix command to clipboard");
            } else {
                self.push_toast("Could not access clipboard");
            }
        }
        if run_whpx_fix {
            match launch_enable_windows_whpx() {
                Ok(()) => self.push_toast("Follow the PowerShell prompt, then restart your PC."),
                Err(e) => self.push_toast(format!("{e:#}")),
            }
        }
        if let Some(rel) = update_rel {
            self.start_launch(Some(rel));
        } else if launch_now {
            self.start_launch(None);
        }
        if open_settings {
            self.show_settings_modal = true;
        }
        if open_uninstall {
            self.show_uninstall_modal = true;
        }
    }

    fn ui_installing(&mut self, ctx: &egui::Context) {
        ui_centered_card(ctx, 470.0, |ui| {
            ui_logo_header(
                ui,
                "Installing QEMU",
                "Your files and current OS stay completely untouched.",
                None,
            );
            ui.add_space(20.0);
            ui_progress_bar(ui, self.job_percent, ctx);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(&self.job_message)
                        .size(12.5)
                        .color(palette::TEXT_MUTED),
                );
                if let Some(pct) = self.job_percent {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{pct}%"))
                                .size(12.5)
                                .color(palette::ACCENT),
                        );
                    });
                }
            });
        });
    }

    fn ui_downloading(&mut self, ctx: &egui::Context) {
        let mut cancel_clicked = false;
        let title = if self.job_phase == "verifying" {
            "Verifying download"
        } else {
            "Downloading Kanso OS"
        };

        ui_centered_card(ctx, 490.0, |ui| {
            ui_logo_header(
                ui,
                title,
                "Downloaded once, verified with SHA-256, and easy to remove anytime.",
                None,
            );
            ui.add_space(20.0);
            ui_progress_bar(ui, self.job_percent, ctx);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let left = match (self.job_phase.as_str(), self.job_bytes_total) {
                    ("downloading", Some(total)) => {
                        format!(
                            "{} / {}",
                            format_bytes(self.job_bytes_done),
                            format_bytes(total)
                        )
                    }
                    _ => self.job_message.clone(),
                };
                ui.label(RichText::new(left).size(12.5).color(palette::TEXT_MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let mut parts = Vec::new();
                    if let Some(p) = self.job_percent {
                        parts.push(format!("{p}%"));
                    }
                    if let Some(spd) = self.job_speed_bps {
                        parts.push(format!("{}/s", format_bytes(spd)));
                    }
                    if let Some(eta) = self.job_eta_secs {
                        parts.push(format!(
                            "{} left",
                            format_duration(Duration::from_secs(eta))
                        ));
                    }
                    ui.label(
                        RichText::new(parts.join(" · "))
                            .size(12.5)
                            .color(palette::ACCENT),
                    );
                });
            });
            ui.add_space(18.0);
            ui.vertical_centered(|ui| {
                if ui.button("Cancel").clicked() {
                    cancel_clicked = true;
                }
            });
        });

        if cancel_clicked {
            self.download_cancel.store(true, Ordering::Relaxed);
        }
    }

    fn ui_running(&mut self, ctx: &egui::Context) {
        let any_overlay = self.show_tour
            || self.show_options
            || self.show_settings_modal
            || self.show_uninstall_modal
            || self.pending_resolution_restart.is_some()
            || egui::Popup::is_any_open(ctx);
        if self.any_overlay_open != any_overlay {
            self.any_overlay_open = any_overlay;
            self.sync_capture();
        }
        if !self.show_tour && !self.show_options {
            self.popover_rect = None;
        }

        // Minimal top HUD bar (windowed: fixed 42px bar; fullscreen: folded tab + slide-down HUD)
        if !self.is_fullscreen {
            egui::TopBottomPanel::top("kanso_hud_bar")
                .exact_height(42.0)
                .show_separator_line(false)
                .frame(
                    egui::Frame::NONE
                        .fill(palette::BG_BASE)
                        .inner_margin(egui::Margin::symmetric(14, 0)),
                )
                .show(ctx, |ui| {
                    let bar_rect = ui.max_rect();
                    self.ui_hud_contents(ui);
                    // Crisp 1px bottom hairline divider across the full panel width.
                    ui.painter().hline(
                        bar_rect.left() - 14.0..=bar_rect.right() + 14.0,
                        bar_rect.bottom(),
                        Stroke::new(1.0, palette::BORDER),
                    );
                });
        }

        // Live viewport canvas
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette::BG_DEEP))
            .show(ctx, |ui| {
                let avail = ui.max_rect();
                let ppp = ctx.pixels_per_point();
                self.schedule_autofit_resize(avail.size(), ppp);

                // Aspect-preserving fit inside available area
                let draw_rect = if self.fb_size.0 > 0 && self.fb_size.1 > 0 {
                    fit_aspect(avail, self.fb_size.0 as f32, self.fb_size.1 as f32)
                } else {
                    avail
                };
                self.canvas_rect = draw_rect;

                if let Some(ref tex) = self.fb_texture {
                    ui.painter().image(
                        tex.id(),
                        draw_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }

                // Hide the host OS cursor inside the active VM canvas so only the guest cursor shows.
                let hover_pos = ui.input(|i| i.pointer.hover_pos());
                let center_x = avail.center().x;
                let over_tab = self.is_fullscreen
                    && hover_pos.is_some_and(|p| p.y < 22.0 && (p.x - center_x).abs() < 56.0);
                let over_hud = if self.is_fullscreen {
                    over_tab || (self.hud_reveal > 0.25 && hover_pos.is_some_and(|p| p.y < 60.0))
                } else {
                    hover_pos.is_some_and(|p| p.y <= 44.0)
                };
                if self.pointer_over_hud != over_hud {
                    self.pointer_over_hud = over_hud;
                    self.sync_capture();
                }
                let over_boot_btn = self
                    .boot_console_btn_rect
                    .is_some_and(|r| hover_pos.is_some_and(|p| r.contains(p)));
                let in_canvas = hover_pos.is_some_and(|p| draw_rect.contains(p))
                    && !over_hud
                    && !over_boot_btn
                    && !any_overlay
                    && self.boot_curtain_alpha < 0.1;
                self.pointer_in_canvas = in_canvas;

                if in_canvas {
                    ctx.set_cursor_icon(egui::CursorIcon::None);
                }

                // Boot curtain overlay (fades out automatically when desktop is visually ready)
                if self.boot_curtain_alpha > 0.005 {
                    self.boot_console_btn_rect = None;
                    self.ui_boot_curtain(ctx, ui.painter(), avail);
                } else if self.boot_curtain_dismissed && self.boot_stage != BootStage::Ready {
                    let area_resp = egui::Area::new(Id::new("boot_console_hide"))
                        .order(egui::Order::Foreground)
                        .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -20.0))
                        .show(ctx, |ui| {
                            egui::Frame::NONE
                                .fill(palette::HUD_BG)
                                .stroke(Stroke::new(1.0, palette::BORDER_STRONG))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(6, 4))
                                .show(ui, |ui| {
                                    if hud_ghost_button(
                                        ui,
                                        "Hide boot console",
                                        false,
                                        palette::TEXT_PRIMARY,
                                        palette::GHOST_HOVER,
                                    )
                                    .clicked()
                                    {
                                        self.boot_curtain_dismissed = false;
                                        self.boot_curtain_alpha = 1.0;
                                    }
                                });
                        });
                    self.boot_console_btn_rect = Some(area_resp.response.rect);
                } else {
                    self.boot_console_btn_rect = None;
                }
            });

        // Floating auto-hiding top-edge HUD pill + non-overlapping folded pull-tab in fullscreen mode
        if self.is_fullscreen {
            let screen_center_x = ctx.viewport_rect().center().x;
            let hover_pos = ctx.input(|i| i.pointer.hover_pos());
            let dt = ctx.input(|i| i.stable_dt).min(0.05);
            let want_open = self.show_options
                || self.show_tour
                || hover_pos.is_some_and(|p| {
                    if self.hud_reveal > 0.25 {
                        p.y < 60.0
                    } else {
                        p.y < 6.0 || (p.y < 22.0 && (p.x - screen_center_x).abs() < 56.0)
                    }
                });
            let target = if want_open { 1.0 } else { 0.0 };
            if (self.hud_reveal - target).abs() > 0.01 {
                let speed = if want_open { 8.0 } else { 5.0 };
                self.hud_reveal += (target - self.hud_reveal) * (dt * speed).min(1.0);
                ctx.request_repaint();
            } else {
                self.hud_reveal = target;
            }

            if self.hud_reveal <= 0.20 {
                // Only render the folded pull-tab while HUD is hidden (never overlaps expanded HUD).
                let tab_t = (1.0 - self.hud_reveal / 0.20).clamp(0.0, 1.0);
                egui::Area::new(Id::new("kanso_fs_tab"))
                    .order(egui::Order::Foreground)
                    .anchor(Align2::CENTER_TOP, Vec2::ZERO)
                    .show(ctx, |ui| {
                        ui.multiply_opacity(tab_t);
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(88.0, 18.0), egui::Sense::click());
                        let rounding = CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: 8,
                            se: 8,
                        };
                        ui.painter().rect_filled(rect, rounding, palette::HUD_BG);
                        ui.painter().rect_stroke(
                            rect,
                            rounding,
                            Stroke::new(1.0, palette::BORDER_STRONG),
                            egui::StrokeKind::Inside,
                        );
                        let handle_color = if resp.hovered() {
                            palette::TEXT_PRIMARY
                        } else {
                            palette::TEXT_MUTED
                        };
                        let handle = Rect::from_center_size(
                            rect.center() + Vec2::new(0.0, 0.5),
                            Vec2::new(28.0, 2.5),
                        );
                        ui.painter()
                            .rect_filled(handle, CornerRadius::same(255), handle_color);
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            self.hud_reveal = 1.0;
                        }
                    });
            } else {
                // Uniform opacity fade on the entire HUD (background + border + text + controls together).
                let t = ((self.hud_reveal - 0.20) / 0.80).clamp(0.0, 1.0);
                let y = -10.0 * (1.0 - t) + 10.0;
                egui::Area::new(Id::new("kanso_fs_hud"))
                    .order(egui::Order::Foreground)
                    .anchor(Align2::CENTER_TOP, Vec2::new(0.0, y))
                    .show(ctx, |ui| {
                        ui.multiply_opacity(t);
                        egui::Frame::NONE
                            .fill(palette::HUD_BG)
                            .stroke(Stroke::new(1.0, palette::BORDER_STRONG))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(egui::Margin::symmetric(12, 6))
                            .shadow(egui::Shadow {
                                offset: [0, 8],
                                blur: 24,
                                spread: 0,
                                color: theme::rgba(0, 0, 0, 120),
                            })
                            .show(ui, |ui| {
                                ui.set_max_width(860.0);
                                self.ui_hud_contents(ui);
                            });
                    });
            }
        }

        // Floating popovers (never resize or crush the VM viewport)
        if self.show_options {
            self.ui_options_popover(ctx);
        } else if self.show_tour {
            self.ui_shortcuts_popover(ctx);
        }
    }

    fn ui_boot_curtain(&mut self, ctx: &egui::Context, painter: &egui::Painter, rect: Rect) {
        let a = self.boot_curtain_alpha;
        painter.rect_filled(rect, CornerRadius::ZERO, with_alpha(palette::BG_DEEP, a));
        theme::paint_smooth_glow(ctx, painter, rect.center() - Vec2::new(0.0, 28.0), 300.0, a);

        let logo_rect =
            Rect::from_center_size(rect.center() - Vec2::new(0.0, 56.0), Vec2::splat(64.0));
        let pulse = 0.92 + 0.08 * ((ctx.input(|i| i.time) as f32 * 2.0).sin());
        theme::paint_kanso_logo(painter, logo_rect, a * pulse);

        let stage_text = self.boot_stage.label();
        painter.text(
            rect.center() + Vec2::new(0.0, 8.0),
            Align2::CENTER_CENTER,
            stage_text,
            FontId::proportional(18.0),
            with_alpha(palette::TEXT_PRIMARY, a),
        );

        let bar_rect =
            Rect::from_center_size(rect.center() + Vec2::new(0.0, 40.0), Vec2::new(220.0, 4.0));
        painter.rect_filled(
            bar_rect,
            CornerRadius::same(255),
            with_alpha(palette::SURFACE_ELEVATED, a),
        );
        let phase = ((ctx.input(|i| i.time) as f32) * 0.6) % 1.0;
        let fill_w = 72.0;
        let fx = bar_rect.left() - fill_w + phase * (bar_rect.width() + fill_w);
        let fill_rect = Rect::from_min_max(
            Pos2::new(fx.max(bar_rect.left()), bar_rect.top()),
            Pos2::new((fx + fill_w).min(bar_rect.right()), bar_rect.bottom()),
        );
        if fill_rect.width() > 1.0 {
            painter.rect_filled(
                fill_rect,
                CornerRadius::same(255),
                with_alpha(palette::ACCENT, a),
            );
        }

        let tip_idx = (ctx.input(|i| i.time) as usize) / 5;
        let tip = boot_tip_for_index(tip_idx);
        painter.text(
            rect.center() + Vec2::new(0.0, 72.0),
            Align2::CENTER_CENTER,
            &tip,
            FontId::proportional(12.5),
            with_alpha(palette::TEXT_MUTED, a),
        );

        if a > 0.3 {
            egui::Area::new(Id::new("boot_console_toggle"))
                .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
                .show(ctx, |ui| {
                    let btn = egui::Button::new(
                        RichText::new("Show boot console")
                            .size(12.0)
                            .color(with_alpha(palette::TEXT_DIM, a)),
                    )
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(8));
                    let resp = ui.add(btn);
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        self.boot_curtain_dismissed = true;
                    }
                });
        }
    }

    fn ui_hud_contents(&mut self, ui: &mut egui::Ui) {
        let elapsed = self
            .session_started_at
            .map(|t| t.elapsed())
            .unwrap_or_default();
        let bar_w = ui.available_width();
        let show_timer = bar_w >= 680.0;

        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            // Left: Kanso OS + optional timer + honest Grab Super toggle
            ui.label(
                RichText::new("Kanso OS")
                    .size(13.0)
                    .strong()
                    .color(palette::TEXT_PRIMARY),
            );
            if show_timer {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format_duration(elapsed))
                        .monospace()
                        .size(11.5)
                        .color(palette::TEXT_DIM),
                );
            }
            ui.add_space(4.0);

            let meta = host_meta_key();
            let meta_label = host_meta_key_label();
            let grab_active = self.grab_super_enabled && !self.user_paused_grab;
            let (cap_label, cap_tooltip) = if grab_active {
                (
                    format!("Catch {meta_label}: On"),
                    format!("When on, {meta} shortcuts go to Kanso OS. Hover this bar or press Right Ctrl anytime to use {meta} on your PC."),
                )
            } else {
                (
                    format!("Catch {meta_label}: Off"),
                    format!("When off, {meta} stays on your host desktop. Click to send {meta} shortcuts to Kanso OS."),
                )
            };
            let cap_resp = hud_ghost_button(
                ui,
                &cap_label,
                grab_active,
                if grab_active {
                    palette::ACCENT
                } else {
                    palette::TEXT_MUTED
                },
                palette::SURFACE_ELEVATED,
            )
            .on_hover_text(cap_tooltip);
            if cap_resp.clicked() {
                if self.grab_super_enabled && self.user_paused_grab {
                    self.user_paused_grab = false;
                } else {
                    self.grab_super_enabled = !self.grab_super_enabled;
                    self.user_paused_grab = false;
                }
                self.sync_capture();
            }

            // Right: strictly 4 clean borderless ghost controls (zero overlap even at narrow widths)
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // 4. Power Off (muted coral ghost button)
                let power_resp = hud_ghost_button(
                    ui,
                    "Power Off",
                    false,
                    palette::CORAL,
                    palette::CORAL_BG,
                );
                if power_resp.clicked() {
                    self.stop_active_session(true);
                }

                // 3. Fullscreen
                let fs_label = match (self.is_fullscreen, show_timer) {
                    (true, true) => "Exit Fullscreen (F11)",
                    (true, false) => "Exit Fullscreen",
                    (false, true) => "Fullscreen (F11)",
                    (false, false) => "Fullscreen",
                };
                if hud_ghost_button(
                    ui,
                    fs_label,
                    false,
                    palette::TEXT_MUTED,
                    palette::GHOST_HOVER,
                )
                .clicked()
                {
                    self.set_fullscreen(!self.is_fullscreen);
                }

                // 2. Options popover toggle
                let opt_resp = hud_ghost_button(
                    ui,
                    "Options",
                    self.show_options,
                    palette::TEXT_MUTED,
                    palette::GHOST_HOVER,
                );
                self.options_btn_rect = Some(opt_resp.rect);
                if opt_resp.clicked() {
                    self.show_options = !self.show_options;
                    if self.show_options {
                        self.show_tour = false;
                    }
                }

                // 1. Shortcuts popover toggle
                let done = self.tour_completed.len();
                let sc_label = if done > 0 {
                    format!("Shortcuts ({done}/{})", TOUR_MISSIONS.len())
                } else {
                    "Shortcuts".to_string()
                };
                let sc_resp = hud_ghost_button(
                    ui,
                    &sc_label,
                    self.show_tour,
                    palette::TEXT_MUTED,
                    palette::GHOST_HOVER,
                );
                self.shortcuts_btn_rect = Some(sc_resp.rect);
                if sc_resp.clicked() {
                    self.show_tour = !self.show_tour;
                    if self.show_tour {
                        self.show_options = false;
                    }
                }
            });
        });
    }

    fn ui_options_popover(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_options = false;
            self.popover_rect = None;
            return;
        }

        let pop_w = 228.0;
        let viewport_w = ctx.viewport_rect().width();
        let top_offset = if self.is_fullscreen { 58.0 } else { 50.0 };
        let pop_pos = if let Some(btn) = self.options_btn_rect {
            Pos2::new(
                (btn.center().x - pop_w * 0.5).clamp(12.0, (viewport_w - pop_w - 12.0).max(12.0)),
                btn.bottom() + 8.0,
            )
        } else {
            Pos2::new((viewport_w - pop_w - 12.0).max(12.0), top_offset)
        };

        let mut pick_preset: Option<&'static str> = None;
        let mut do_screenshot = false;
        let mut do_restart = false;
        let mut alias_changed = false;

        let area_resp = egui::Area::new(Id::new("kanso_options_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(pop_pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(palette::SURFACE)
                    .stroke(Stroke::new(1.0, palette::BORDER_STRONG))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(12))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 32,
                        spread: 0,
                        color: theme::rgba(0, 0, 0, 130),
                    })
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 24.0);
                        ui.spacing_mut().item_spacing.y = 3.0;

                        ui.label(
                            RichText::new("Display resolution")
                                .size(11.0)
                                .color(palette::TEXT_DIM),
                        );
                        ui.add_space(3.0);
                        for preset in ["auto", "1920x1080", "1440x900", "1280x720"] {
                            let label = if preset == "auto" { "Auto-fit" } else { preset };
                            let selected = self.resolution_pref == preset;
                            if popover_item_button(ui, label, selected).clicked() {
                                pick_preset = Some(preset);
                            }
                        }

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(4.0);

                        for (label, is_screenshot) in
                            [("Save Screenshot", true), ("Restart VM", false)]
                        {
                            if popover_item_button(ui, label, false).clicked() {
                                if is_screenshot {
                                    do_screenshot = true;
                                } else {
                                    do_restart = true;
                                }
                            }
                        }

                        ui.add_space(4.0);
                        ui.separator();
                        ui.add_space(2.0);

                        if ui
                            .checkbox(
                                &mut self.kanso_key_alias,
                                format!("{} as {}", host_right_alt_name(), host_meta_key()),
                            )
                            .changed()
                        {
                            alias_changed = true;
                        }
                    });
            });
        self.popover_rect = Some(area_resp.response.rect);

        if alias_changed {
            self.save_prefs();
        }
        if let Some(preset) = pick_preset {
            let changed = self.resolution_pref != preset;
            self.resolution_pref = preset.to_string();
            self.pending_resize = None;
            if changed {
                if preset == "auto" {
                    let vp = ctx.viewport_rect();
                    let ppp = ctx.pixels_per_point();
                    let hud_h = if self.is_fullscreen { 0.0 } else { 42.0 };
                    let w = ((vp.width() * ppp).round() as u32).clamp(800, 3840) & !1;
                    let h = (((vp.height() - hud_h).max(480.0) * ppp).round() as u32)
                        .clamp(600, 2160)
                        & !1;
                    if let Some(ref rfb) = self.rfb {
                        rfb.send(RfbCommand::SetDesktopSize {
                            width: w as u16,
                            height: h as u16,
                        });
                    }
                    self.last_sent_resize = None;
                    self.pending_resolution_restart = Some("Auto-fit".to_string());
                } else if let Ok((w, h)) = crate::host::validate_resolution(preset) {
                    if let Some(ref rfb) = self.rfb {
                        rfb.send(RfbCommand::SetDesktopSize {
                            width: w as u16,
                            height: h as u16,
                        });
                    }
                    self.last_sent_resize = Some((w as u16, h as u16));
                    self.pending_resolution_restart = Some(preset.to_string());
                }
                self.save_prefs();
            }
            self.show_options = false;
            self.popover_rect = None;
        }
        if do_screenshot {
            self.take_screenshot();
            self.show_options = false;
            self.popover_rect = None;
        }
        if do_restart {
            if let Some(ref mut qemu) = self.qemu_session {
                qemu.reset();
                self.push_toast("Restarting Kanso OS Live...");
            }
            self.show_options = false;
            self.popover_rect = None;
        }
    }

    fn ui_shortcuts_popover(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_tour = false;
            self.popover_rect = None;
            return;
        }

        let mut to_trigger: Option<usize> = None;
        let mut close_popover = false;
        let done_count = self.tour_completed.len();
        let total = TOUR_MISSIONS.len();
        let pop_w = 308.0;
        let viewport_w = ctx.viewport_rect().width();
        let top_offset = if self.is_fullscreen { 58.0 } else { 50.0 };
        let pop_pos = if let Some(btn) = self.shortcuts_btn_rect {
            Pos2::new(
                (btn.center().x - pop_w * 0.5).clamp(12.0, (viewport_w - pop_w - 12.0).max(12.0)),
                btn.bottom() + 8.0,
            )
        } else {
            Pos2::new((viewport_w - pop_w - 12.0).max(12.0), top_offset)
        };

        let area_resp = egui::Area::new(Id::new("kanso_shortcuts_popover"))
            .order(egui::Order::Foreground)
            .fixed_pos(pop_pos)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(palette::SURFACE)
                    .stroke(Stroke::new(1.0, palette::BORDER_STRONG))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(egui::Margin::same(16))
                    .shadow(egui::Shadow {
                        offset: [0, 12],
                        blur: 32,
                        spread: 0,
                        color: theme::rgba(0, 0, 0, 130),
                    })
                    .show(ui, |ui| {
                        ui.set_width(pop_w - 32.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Shortcuts")
                                    .size(14.5)
                                    .strong()
                                    .color(palette::TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(format!("{done_count}/{total}"))
                                    .size(12.0)
                                    .color(palette::TEXT_DIM),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if hud_ghost_button(
                                    ui,
                                    "Close",
                                    false,
                                    palette::TEXT_MUTED,
                                    palette::GHOST_HOVER,
                                )
                                .clicked()
                                {
                                    close_popover = true;
                                }
                            });
                        });
                        ui.add_space(6.0);
                        let pct = ((done_count * 100) / total.max(1)) as u8;
                        ui_progress_bar(ui, Some(pct), ctx);
                        ui.add_space(10.0);

                        for (idx, m) in TOUR_MISSIONS.iter().enumerate() {
                            let done = self.tour_completed.contains(m.id);
                            egui::Frame::NONE
                                .fill(if done {
                                    palette::GREEN_SOFT
                                } else {
                                    palette::BG_BASE
                                })
                                .stroke(Stroke::new(1.0, palette::BORDER))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        theme::paint_check_badge(ui, done);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(
                                                RichText::new(m.title)
                                                    .size(12.5)
                                                    .strong()
                                                    .color(palette::TEXT_PRIMARY),
                                            );
                                            ui.label(
                                                RichText::new(localize_shortcut(m.keys_label))
                                                    .monospace()
                                                    .size(10.5)
                                                    .color(palette::TEXT_MUTED),
                                            );
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                let try_btn = egui::Button::new(
                                                    RichText::new("Try")
                                                        .size(11.5)
                                                        .color(palette::ACCENT),
                                                )
                                                .fill(palette::ACCENT_SOFT)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(6));
                                                if ui.add(try_btn).clicked() {
                                                    to_trigger = Some(idx);
                                                }
                                            },
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        }

                        if done_count == total {
                            ui.add_space(4.0);
                            if primary_button(ui, "Download Kanso OS", ui.available_width()) {
                                ctx.open_url(egui::OpenUrl::new_tab(KANSO_DOWNLOAD_URL));
                            }
                        }
                    });
            });
        self.popover_rect = Some(area_resp.response.rect);

        if close_popover {
            self.show_tour = false;
            self.popover_rect = None;
        }
        if let Some(idx) = to_trigger {
            self.trigger_tour_mission(&TOUR_MISSIONS[idx]);
        }
    }

    fn ui_wrapup(&mut self, ctx: &egui::Context, event_loop: &ActiveEventLoop) {
        let mut launch_again = false;
        let mut open_uninstall = false;
        let mut close_app = false;
        let dur = format_duration(self.last_session_duration);
        let done = self.tour_completed.len();
        let total = TOUR_MISSIONS.len();
        let un_label = if self.reclaimable_bytes > 0 {
            format!("Uninstall & Free {}", format_bytes(self.reclaimable_bytes))
        } else {
            "Uninstall Kanso Try".into()
        };

        ui_centered_card(ctx, 480.0, |ui| {
            ui_logo_header(
                ui,
                "Thanks for trying Kanso OS",
                &format!("Session time: {dur} · Tour completed: {done}/{total}\nNothing on your PC was changed."),
                None,
            );
            ui.add_space(22.0);
            if primary_button(ui, "Launch Again", ui.available_width()) {
                launch_again = true;
            }
            ui.add_space(8.0);
            ui.columns(2, |cols| {
                if cols[0]
                    .add_sized(
                        [cols[0].available_width(), 40.0],
                        egui::Button::new("Download Kanso OS"),
                    )
                    .clicked()
                {
                    ctx.open_url(egui::OpenUrl::new_tab(KANSO_DOWNLOAD_URL));
                }
                if cols[1]
                    .add_sized(
                        [cols[1].available_width(), 40.0],
                        egui::Button::new("Close"),
                    )
                    .clicked()
                {
                    close_app = true;
                }
            });
            ui.add_space(10.0);
            ui.vertical_centered(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new(un_label).size(12.5).color(palette::CORAL))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8)),
                    )
                    .clicked()
                {
                    open_uninstall = true;
                }
            });
        });

        if close_app {
            event_loop.exit();
        } else if launch_again {
            self.start_launch(None);
        } else if open_uninstall {
            self.show_uninstall_modal = true;
        }
    }

    fn ui_uninstalling(&mut self, ctx: &egui::Context) {
        ui_centered_card(ctx, 450.0, |ui| {
            ui_logo_header(ui, "Cleaning up", "Removing Kanso Try files...", None);
            ui.add_space(18.0);
            ui_progress_bar(ui, None, ctx);
        });
    }

    fn ui_uninstalled(&mut self, ctx: &egui::Context, event_loop: &ActiveEventLoop) {
        ui_centered_card(ctx, 450.0, |ui| {
            ui_logo_header(
                ui,
                "All clean",
                "Kanso Try and its cached image have been removed from your PC.",
                None,
            );
            ui.add_space(20.0);
            if primary_button(ui, "Close", ui.available_width()) {
                event_loop.exit();
            }
        });
    }

    fn ui_error(&mut self, ctx: &egui::Context) {
        let msg = self
            .error_message
            .clone()
            .unwrap_or_else(|| "An unexpected error occurred.".into());
        let copy_cmd = self.error_copy_cmd.clone();
        let mut go_back = false;
        let mut copy_clicked = false;

        ui_centered_card(ctx, 510.0, |ui| {
            ui_logo_header(
                ui,
                "Something went wrong",
                "Nothing on your PC was changed.",
                None,
            );
            ui.add_space(16.0);
            egui::Frame::NONE
                .fill(palette::CORAL_BG)
                .stroke(Stroke::new(1.0, with_alpha(palette::CORAL, 0.35)))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::same(14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&msg).size(12.5).color(palette::CORAL));
                });
            if let Some(ref cmd) = copy_cmd {
                ui.add_space(10.0);
                egui::Frame::NONE
                    .fill(palette::BG_BASE)
                    .stroke(Stroke::new(1.0, palette::BORDER))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(cmd)
                                .monospace()
                                .size(11.0)
                                .color(palette::TEXT_MUTED),
                        );
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.small_button("Copy command").clicked() {
                        copy_clicked = true;
                    }
                });
            }
            ui.add_space(18.0);
            if primary_button(ui, "Try again", ui.available_width()) {
                go_back = true;
            }
        });

        if copy_clicked {
            if let Some(cmd) = copy_cmd {
                if copy_to_clipboard(&cmd) {
                    self.push_toast("Copied command to clipboard");
                } else {
                    self.push_toast("Could not access clipboard");
                }
            }
        }
        if go_back {
            self.error_message = None;
            self.error_copy_cmd = None;
            self.refresh_host_status();
            self.screen = if self.qemu_ready && self.ovmf_ready {
                Screen::Welcome
            } else {
                Screen::Setup
            };
        }
    }

    fn ui_settings_modal(&mut self, ctx: &egui::Context) {
        let mut close =
            !egui::Popup::is_any_open(ctx) && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let rec_ram = recommended_try_ram_mb(host_ram_mb());
        let rec_cpus = recommended_try_cpus(host_cpus());

        egui::Window::new("Settings")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(420.0, 0.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Defaults are tuned automatically for your PC.")
                        .size(12.5)
                        .color(palette::TEXT_MUTED),
                );
                ui.add_space(12.0);

                egui::Grid::new("settings_grid")
                    .num_columns(2)
                    .spacing([14.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Memory (RAM)");
                        egui::ComboBox::from_id_salt("set_ram")
                            .width(190.0)
                            .selected_text(format_ram_label(self.ram_mb))
                            .show_ui(ui, |ui| {
                                for mb in [2048u32, 4096, 6144, 8192] {
                                    let suffix = if mb == rec_ram { " (Recommended)" } else { "" };
                                    ui.selectable_value(
                                        &mut self.ram_mb,
                                        mb,
                                        format!("{}{suffix}", format_ram_label(mb)),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("CPU cores");
                        egui::ComboBox::from_id_salt("set_cpus")
                            .width(190.0)
                            .selected_text(format!("{} cores", self.cpus))
                            .show_ui(ui, |ui| {
                                for c in [2u32, 4, 6, 8] {
                                    let suffix = if c == rec_cpus { " (Recommended)" } else { "" };
                                    ui.selectable_value(
                                        &mut self.cpus,
                                        c,
                                        format!("{c} cores{suffix}"),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Display");
                        egui::ComboBox::from_id_salt("set_res")
                            .width(190.0)
                            .selected_text(if self.resolution_pref == "auto" {
                                "Auto-fit window"
                            } else {
                                self.resolution_pref.as_str()
                            })
                            .show_ui(ui, |ui| {
                                for p in ["auto", "1920x1080", "1440x900", "1280x720"] {
                                    let lbl = if p == "auto" { "Auto-fit window" } else { p };
                                    ui.selectable_value(&mut self.resolution_pref, p.into(), lbl);
                                }
                            });
                        ui.end_row();

                        ui.label("Audio backend");
                        ui.label(
                            RichText::new(&self.audio_backend)
                                .monospace()
                                .color(palette::TEXT_MUTED),
                        );
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.checkbox(
                    &mut self.kanso_key_alias,
                    "Use Right Alt / Option as an extra Kanso Super key",
                );
                ui.checkbox(&mut self.start_fullscreen, "Start in fullscreen mode");

                ui.add_space(8.0);
                ui.label(
                    RichText::new("Local ISO override (optional)")
                        .size(12.0)
                        .color(palette::TEXT_MUTED),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.local_iso_override)
                        .hint_text("Leave blank to use official Kanso OS ISO")
                        .desired_width(f32::INFINITY),
                );

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Done").clicked() {
                            close = true;
                        }
                    });
                });
            });

        if close {
            self.save_prefs();
            self.show_settings_modal = false;
        }
    }

    fn ui_uninstall_modal(&mut self, ctx: &egui::Context) {
        let mut cancel =
            !egui::Popup::is_any_open(ctx) && ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let mut confirm = false;
        let removal = self.tracked_removal.clone();

        egui::Window::new("Uninstall Kanso Try?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(410.0, 0.0))
            .show(ctx, |ui| {
                ui.label("This cleanly removes everything Kanso Try placed on your PC:");
                ui.add_space(8.0);
                if let Some(ref sz) = self.cached_iso_size {
                    ui.label(format!("  - Cached Kanso OS ISO ({sz})"));
                }
                ui.label("  - The kanso-try launcher and cache folder");
                if cfg!(windows) {
                    ui.label("  - The PATH entry added for kanso-try");
                }
                if let Some(ref plan) = removal {
                    ui.add_space(10.0);
                    ui.checkbox(
                        &mut self.remove_deps_checked,
                        format!("Also remove {} (installed by Kanso Try)", plan.label),
                    );
                    ui.label(
                        RichText::new(&plan.display_command)
                            .monospace()
                            .size(11.0)
                            .color(palette::TEXT_DIM),
                    );
                }
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Uninstall").color(Color32::WHITE))
                                    .fill(Color32::from_rgb(0xC6, 0x36, 0x36)),
                            )
                            .clicked()
                        {
                            confirm = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if cancel {
            self.show_uninstall_modal = false;
        }
        if confirm {
            self.start_uninstall();
        }
    }

    fn ui_resolution_restart_modal(&mut self, ctx: &egui::Context) {
        let Some(label) = self.pending_resolution_restart.clone() else {
            return;
        };
        let mut restart_now = false;
        let mut later =
            !egui::Popup::is_any_open(ctx) && ctx.input(|i| i.key_pressed(egui::Key::Escape));

        egui::Window::new("Restart VM to apply resolution?")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .fixed_size(Vec2::new(390.0, 0.0))
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "Display resolution is set to {label}. Restart Kanso OS now so the new resolution takes effect?"
                    ))
                    .size(13.0)
                    .color(palette::TEXT_MUTED),
                );
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let restart_btn = egui::Button::new(
                            RichText::new("Restart Now")
                                .strong()
                                .color(palette::ACCENT_INK),
                        )
                        .fill(palette::ACCENT)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8));
                        if ui.add(restart_btn).clicked() {
                            restart_now = true;
                        }
                        if ui.button("Later").clicked() {
                            later = true;
                        }
                    });
                });
            });

        if restart_now {
            self.pending_resolution_restart = None;
            if let Some(iso) = self.active_iso_path.clone().filter(|p| p.is_file()) {
                self.boot_iso(iso);
                self.push_toast(format!("Restarting Kanso OS Live at {label}..."));
            } else if let Some(ref mut qemu) = self.qemu_session {
                qemu.reset();
                self.boot_stage = BootStage::Connecting;
                self.boot_curtain_alpha = 1.0;
                self.boot_curtain_dismissed = false;
                self.boot_started_at = Some(Instant::now());
                self.push_toast("Restarting Kanso OS Live...");
            }
        } else if later {
            self.pending_resolution_restart = None;
        }
    }

    fn ui_toast(&self, ctx: &egui::Context) {
        let Some((ref text, shown_at)) = self.toast else {
            return;
        };
        let age = shown_at.elapsed().as_secs_f32();
        let alpha = if age > 2.4 {
            (1.0 - (age - 2.4) / 0.6).clamp(0.0, 1.0)
        } else {
            1.0
        };
        egui::Area::new(Id::new("kanso_toast"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(with_alpha(palette::HUD_BG, alpha * 0.96))
                    .stroke(Stroke::new(1.0, with_alpha(palette::BORDER_STRONG, alpha)))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .shadow(egui::Shadow {
                        offset: [0, 6],
                        blur: 18,
                        spread: 0,
                        color: theme::rgba(0, 0, 0, (100.0 * alpha) as u8),
                    })
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(text)
                                .size(12.5)
                                .color(with_alpha(palette::TEXT_PRIMARY, alpha)),
                        );
                    });
            });
    }

    fn handle_guest_pointer_event(&mut self, event: &WindowEvent) -> bool {
        if self.screen != Screen::Running || self.rfb.is_none() {
            return false;
        }
        let ppp = match self.gl_window {
            Some(ref glw) => glw.window.scale_factor() as f32,
            None => return false,
        };

        // Dismiss open popovers when clicking back onto the VM canvas outside the popover.
        if self.any_overlay_open {
            if self.show_options || self.show_tour {
                if let WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: MouseButton::Left,
                    ..
                } = event
                {
                    let in_popover = self
                        .popover_rect
                        .is_some_and(|r| r.contains(self.pointer_pos));
                    if !in_popover && self.canvas_rect.contains(self.pointer_pos) {
                        self.show_options = false;
                        self.show_tour = false;
                        self.popover_rect = None;
                        self.any_overlay_open =
                            self.show_settings_modal || self.show_uninstall_modal;
                        self.sync_capture();
                        return true;
                    }
                } else if let WindowEvent::CursorMoved { position, .. } = event {
                    self.pointer_pos = Pos2::new(position.x as f32 / ppp, position.y as f32 / ppp);
                }
            }
            return false;
        }

        let mut resume_capture = false;
        let mut send_cmds: Vec<RfbCommand> = Vec::new();
        let mut handled = false;

        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let logical = Pos2::new(position.x as f32 / ppp, position.y as f32 / ppp);
                self.pointer_pos = logical;
                let center_x = self.canvas_rect.center().x;
                let over_tab =
                    self.is_fullscreen && logical.y < 22.0 && (logical.x - center_x).abs() < 56.0;
                let over_hud = if self.is_fullscreen {
                    over_tab || (self.hud_reveal > 0.25 && logical.y < 60.0)
                } else {
                    logical.y <= 44.0
                };
                if self.pointer_over_hud != over_hud {
                    self.pointer_over_hud = over_hud;
                    self.sync_capture();
                }
                let over_boot_btn = self
                    .boot_console_btn_rect
                    .is_some_and(|r| r.contains(logical));
                if !over_hud
                    && !over_boot_btn
                    && self.canvas_rect.contains(logical)
                    && self.fb_size.0 > 0
                    && self.fb_size.1 > 0
                {
                    let (gx, gy) = map_to_guest(logical, self.canvas_rect, self.fb_size);
                    send_cmds.push(RfbCommand::Pointer {
                        x: gx,
                        y: gy,
                        buttons: self.pointer_buttons,
                    });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if !self.pointer_in_canvas {
                    return false;
                }
                let down = *state == ElementState::Pressed;
                if down && self.grab_super_enabled && self.user_paused_grab {
                    resume_capture = true;
                }
                let bit = match button {
                    MouseButton::Left => 1 << 0,
                    MouseButton::Middle => 1 << 1,
                    MouseButton::Right => 1 << 2,
                    _ => return false,
                };
                if down {
                    self.pointer_buttons |= bit;
                } else {
                    self.pointer_buttons &= !bit;
                }
                let (gx, gy) = map_to_guest(self.pointer_pos, self.canvas_rect, self.fb_size);
                send_cmds.push(RfbCommand::Pointer {
                    x: gx,
                    y: gy,
                    buttons: self.pointer_buttons,
                });
                handled = true;
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if !self.pointer_in_canvas {
                    return false;
                }
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (*x, *y),
                    MouseScrollDelta::PixelDelta(p) => (p.x as f32 / 24.0, p.y as f32 / 24.0),
                };
                let (gx, gy) = map_to_guest(self.pointer_pos, self.canvas_rect, self.fb_size);
                if dy.abs() > 0.05 {
                    let bit = if dy > 0.0 { 1 << 3 } else { 1 << 4 };
                    send_cmds.push(RfbCommand::Scroll {
                        x: gx,
                        y: gy,
                        buttons: self.pointer_buttons,
                        scroll_bit: bit,
                    });
                }
                if dx.abs() > 0.05 {
                    let bit = if dx > 0.0 { 1 << 5 } else { 1 << 6 };
                    send_cmds.push(RfbCommand::Scroll {
                        x: gx,
                        y: gy,
                        buttons: self.pointer_buttons,
                        scroll_bit: bit,
                    });
                }
                handled = true;
            }
            _ => {}
        }

        if resume_capture {
            self.user_paused_grab = false;
            self.sync_capture();
        }
        if let Some(ref rfb) = self.rfb {
            for cmd in send_cmds {
                rfb.send(cmd);
            }
        }
        handled
    }
}

impl ApplicationHandler<AppEvent> for TryApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gl_window.is_some() {
            return;
        }
        let gl_window = unsafe { GlutinWindowContext::new(event_loop) };
        let gl = unsafe {
            glow::Context::from_loader_function(|s| {
                let c = std::ffi::CString::new(s).expect("valid GL symbol name");
                gl_window.get_proc_address(&c)
            })
        };
        let gl = Arc::new(gl);
        let egui_glow = egui_glow::EguiGlow::new(event_loop, gl.clone(), None, None, true);
        theme::apply_theme(&egui_glow.egui_ctx);

        let proxy = self.proxy.clone();
        egui_glow
            .egui_ctx
            .set_request_repaint_callback(move |info| {
                let _ = proxy.send_event(AppEvent::Redraw(info.delay));
            });

        let hook_tx = self.win_hook_tx.take();
        let wake_proxy = self.proxy.clone();
        let cap = KeyboardCapture::new(
            &gl_window.window,
            hook_tx,
            Some(Arc::new(move || {
                let _ = wake_proxy.send_event(AppEvent::Wake);
            })),
        );
        self.window_inner_size = gl_window.window.inner_size();
        self.window_scale_factor = gl_window.window.scale_factor();
        gl_window.window.set_visible(true);

        self.capture = Some(cap);
        self.gl_window = Some(gl_window);
        self.gl = Some(gl);
        self.egui_glow = Some(egui_glow);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match &event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.stop_active_session(false);
                event_loop.exit();
                return;
            }
            WindowEvent::Resized(size) => {
                self.window_inner_size = *size;
                if let Some(ref glw) = self.gl_window {
                    self.window_scale_factor = glw.window.scale_factor();
                    glw.resize(*size);
                    if self.pending_fullscreen.is_none() {
                        let fs = glw.window.fullscreen().is_some();
                        if fs != self.is_fullscreen {
                            self.is_fullscreen = fs;
                            self.hud_reveal = if fs { 0.0 } else { 1.0 };
                        }
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.window_scale_factor = *scale_factor;
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = *focused;
                self.sync_capture();
                if !*focused {
                    if let Some(ref glw) = self.gl_window {
                        glw.window.set_cursor_visible(true);
                    }
                }
            }
            WindowEvent::Occluded(occluded) => {
                self.window_occluded = *occluded;
                if !*occluded {
                    if let Some(ref glw) = self.gl_window {
                        glw.window.request_redraw();
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.draw_frame(event_loop);
                return;
            }
            WindowEvent::KeyboardInput { event: key_ev, .. } => {
                if self.screen == Screen::Running && !self.any_overlay_open {
                    if let PhysicalKey::Code(code) = key_ev.physical_key {
                        let down = key_ev.state == ElementState::Pressed;
                        if down && code == KeyCode::F11 && !key_ev.repeat {
                            self.set_fullscreen(!self.is_fullscreen);
                            return;
                        }
                        if self.pointer_over_hud {
                            return;
                        }
                        if self.is_captured() {
                            let shift_held = self.pressed_guest_keys.contains(&0x2A)
                                || self.pressed_guest_keys.contains(&0x36);
                            if down
                                && (code == KeyCode::ControlRight
                                    || (code == KeyCode::Escape && shift_held))
                            {
                                self.user_paused_grab = true;
                                self.sync_capture();
                                self.push_toast(format!(
                                    "{} returned to host - click VM to resume",
                                    host_meta_key()
                                ));
                                return;
                            }
                        }
                        let is_super_key = matches!(code, KeyCode::SuperLeft | KeyCode::SuperRight)
                            || (self.kanso_key_alias && code == KeyCode::AltRight);
                        if is_super_key && !self.is_captured() {
                            return;
                        }
                        let mapped = if self.kanso_key_alias && code == KeyCode::AltRight {
                            Some(xt::SUPER_L)
                        } else {
                            rfb::winit_keycode_to_xt(code)
                        };
                        if let Some(xt_code) = mapped {
                            self.send_guest_key(xt_code, down);
                            return;
                        }
                    }
                }
            }
            _ => {}
        }

        if self.handle_guest_pointer_event(&event) {
            if let Some(ref glw) = self.gl_window {
                glw.window.request_redraw();
            }
            return;
        }

        if let (Some(ref mut egui_glow), Some(ref glw)) = (&mut self.egui_glow, &self.gl_window) {
            let resp = egui_glow.on_window_event(&glw.window, &event);
            if resp.repaint {
                glw.window.request_redraw();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Redraw(delay) => {
                self.repaint_delay = delay;
                if delay.is_zero() {
                    if let Some(ref glw) = self.gl_window {
                        glw.window.request_redraw();
                    }
                }
            }
            AppEvent::Wake => {
                if !self.window_occluded {
                    if let Some(ref glw) = self.gl_window {
                        glw.window.request_redraw();
                    }
                }
            }
        }
    }

    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: winit::event::StartCause) {
        if let winit::event::StartCause::ResumeTimeReached { .. } = cause {
            if let Some(ref glw) = self.gl_window {
                glw.window.request_redraw();
            }
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.stop_active_session(false);
        self.capture = None;
        if let Some(mut egui_glow) = self.egui_glow.take() {
            egui_glow.destroy();
        }
        self.gl = None;
        self.gl_window = None;
    }
}

impl TryApp {
    fn draw_frame(&mut self, event_loop: &ActiveEventLoop) {
        let mut egui_glow = match self.egui_glow.take() {
            Some(eg) => eg,
            None => return,
        };
        let glw = match self.gl_window.take() {
            Some(g) => g,
            None => {
                self.egui_glow = Some(egui_glow);
                return;
            }
        };
        let gl = match self.gl.take() {
            Some(c) => c,
            None => {
                self.egui_glow = Some(egui_glow);
                self.gl_window = Some(glw);
                return;
            }
        };

        self.window_inner_size = glw.window.inner_size();
        self.window_scale_factor = glw.window.scale_factor();

        let ctx = egui_glow.egui_ctx.clone();
        egui_glow.run(&glw.window, |egui_ctx| {
            self.render_ui(egui_ctx, event_loop);
        });

        if let Some(want_fs) = self.pending_fullscreen.take() {
            if want_fs {
                glw.window
                    .set_fullscreen(Some(Fullscreen::Borderless(glw.window.current_monitor())));
            } else {
                glw.window.set_fullscreen(None);
            }
        }

        let delay = self.repaint_delay;
        event_loop.set_control_flow(if delay.is_zero() {
            glw.window.request_redraw();
            ControlFlow::Poll
        } else if let Some(when) = Instant::now().checked_add(delay) {
            ControlFlow::WaitUntil(when)
        } else {
            ControlFlow::Wait
        });

        unsafe {
            use glow::HasContext;
            let [r, g, b, _] = palette::BG_DEEP.to_srgba_unmultiplied();
            gl.clear_color(r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        egui_glow.paint(&glw.window);
        glw.swap_buffers();
        let _ = ctx;

        self.gl = Some(gl);
        self.gl_window = Some(glw);
        self.egui_glow = Some(egui_glow);
    }
}

fn fit_aspect(bounds: Rect, src_w: f32, src_h: f32) -> Rect {
    if src_w <= 0.0 || src_h <= 0.0 || bounds.width() <= 0.0 || bounds.height() <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / src_w).min(bounds.height() / src_h);
    let w = src_w * scale;
    let h = src_h * scale;
    Rect::from_center_size(bounds.center(), Vec2::new(w, h))
}

fn map_to_guest(pos: Pos2, canvas: Rect, fb_size: (u16, u16)) -> (u16, u16) {
    let u = ((pos.x - canvas.left()) / canvas.width().max(1.0)).clamp(0.0, 1.0);
    let v = ((pos.y - canvas.top()) / canvas.height().max(1.0)).clamp(0.0, 1.0);
    let gx = (u * (fb_size.0.saturating_sub(1) as f32)).round() as u16;
    let gy = (v * (fb_size.1.saturating_sub(1) as f32)).round() as u16;
    (gx, gy)
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn read_lines_streaming<R: Read>(mut reader: R, mut on_line: impl FnMut(&str)) {
    let mut buf = [0u8; 512];
    let mut pending = Vec::new();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !pending.is_empty() {
                            on_line(&String::from_utf8_lossy(&pending));
                            pending.clear();
                        }
                    } else if pending.len() < 4096 {
                        pending.push(b);
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        on_line(&String::from_utf8_lossy(&pending));
    }
}

fn write_rgba_png(path: &PathBuf, width: u16, height: u16, rgba: &[u8]) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let w = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, u32::from(width), u32::from(height));
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    Ok(())
}

fn copy_to_clipboard(text: &str) -> bool {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };

    for (prog, args) in candidates {
        let mut cmd = Command::new(prog);
        configure_background_command(&mut cmd);
        if let Ok(mut child) = cmd
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if let Ok(status) = child.wait() {
                if status.success() {
                    return true;
                }
            }
        }
    }
    false
}

fn hud_ghost_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    text_color: Color32,
    hover_fill: Color32,
) -> egui::Response {
    let font = FontId::proportional(12.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text_color);
    let size = Vec2::new(galley.size().x + 18.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let hovered = resp.hovered();
    let fill = if active {
        palette::ACCENT_SOFT
    } else if hovered {
        hover_fill
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
    }
    let fg = if active {
        palette::ACCENT
    } else if hovered && text_color == palette::TEXT_MUTED {
        palette::TEXT_PRIMARY
    } else {
        text_color
    };
    ui.painter()
        .text(rect.center(), Align2::CENTER_CENTER, label, font, fg);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn popover_item_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let desired = Vec2::new(ui.available_width(), 28.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered();
    let fill = if selected {
        palette::ACCENT_SOFT
    } else if hovered {
        palette::GHOST_HOVER
    } else {
        Color32::TRANSPARENT
    };
    if fill != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
    }
    let fg = if selected {
        palette::ACCENT
    } else {
        palette::TEXT_PRIMARY
    };
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.5),
        fg,
    );
    if selected {
        ui.painter().text(
            Pos2::new(rect.right() - 10.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "Active",
            FontId::proportional(10.5),
            palette::ACCENT,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

fn ui_centered_card(ctx: &egui::Context, max_w: f32, content: impl FnOnce(&mut egui::Ui)) {
    let cache_id = Id::new("kanso_card_h");
    let cached_h = ctx.data(|d| d.get_temp::<f32>(cache_id)).unwrap_or(420.0);
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(palette::BG_DEEP))
        .show(ctx, |ui| {
            let rect = ui.max_rect();
            theme::paint_smooth_glow(
                ctx,
                ui.painter(),
                Pos2::new(rect.center().x, rect.top() + rect.height() * 0.34),
                rect.height().max(480.0) * 0.55,
                1.0,
            );
            ui.vertical_centered(|ui| {
                let top_pad = ((rect.height() - cached_h) * 0.46).max(20.0);
                ui.add_space(top_pad);
                let frame_resp = egui::Frame::NONE
                    .fill(palette::SURFACE)
                    .stroke(Stroke::new(1.0, palette::BORDER))
                    .corner_radius(CornerRadius::same(18))
                    .inner_margin(egui::Margin::symmetric(32, 28))
                    .shadow(egui::Shadow {
                        offset: [0, 16],
                        blur: 40,
                        spread: 0,
                        color: theme::rgba(0, 0, 0, 100),
                    })
                    .show(ui, |ui| {
                        ui.set_width(max_w.min(rect.width() - 48.0));
                        content(ui);
                    });
                let new_h = frame_resp.response.rect.height();
                if (new_h - cached_h).abs() > 1.0 {
                    ctx.data_mut(|d| d.insert_temp(cache_id, new_h));
                    ctx.request_repaint();
                }
            });
        });
}

fn ui_logo_header(ui: &mut egui::Ui, title: &str, subtitle: &str, badge: Option<&str>) {
    ui.vertical_centered(|ui| {
        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), egui::Sense::hover());
        theme::paint_kanso_logo(ui.painter(), logo_rect, 1.0);
        ui.add_space(12.0);

        let title_font = FontId::proportional(24.0);
        if let Some(b) = badge {
            let title_g = ui.painter().layout_no_wrap(
                title.to_string(),
                title_font.clone(),
                palette::TEXT_PRIMARY,
            );
            let badge_font = FontId::proportional(11.0);
            let badge_g =
                ui.painter()
                    .layout_no_wrap(b.to_string(), badge_font.clone(), palette::ACCENT);
            let badge_w = badge_g.size().x + 14.0;
            let badge_h = 20.0;
            let gap = 9.0;
            let total_w = title_g.size().x + gap + badge_w;
            let (row_rect, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), 32.0), egui::Sense::hover());
            let start_x = row_rect.center().x - total_w * 0.5;
            let cy = row_rect.center().y;
            ui.painter().text(
                Pos2::new(start_x, cy),
                Align2::LEFT_CENTER,
                title,
                title_font,
                palette::TEXT_PRIMARY,
            );
            let badge_rect = Rect::from_min_size(
                Pos2::new(start_x + title_g.size().x + gap, cy - badge_h * 0.5 + 1.0),
                Vec2::new(badge_w, badge_h),
            );
            ui.painter()
                .rect_filled(badge_rect, CornerRadius::same(255), palette::ACCENT_SOFT);
            ui.painter().text(
                badge_rect.center(),
                Align2::CENTER_CENTER,
                b,
                badge_font,
                palette::ACCENT,
            );
        } else {
            ui.label(
                RichText::new(title)
                    .font(title_font)
                    .strong()
                    .color(palette::TEXT_PRIMARY),
            );
        }

        ui.add_space(6.0);
        ui.label(
            RichText::new(subtitle)
                .size(13.0)
                .color(palette::TEXT_MUTED),
        );
    });
}

fn primary_button(ui: &mut egui::Ui, label: &str, width: f32) -> bool {
    let desired = Vec2::new(width, 44.0);
    let (rect, resp) = ui.allocate_exact_size(desired, egui::Sense::click());
    let hovered = resp.hovered();
    let fill = if resp.is_pointer_button_down_on() {
        palette::ACCENT
    } else if hovered {
        palette::ACCENT_HOVER
    } else {
        palette::ACCENT
    };
    ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(14.5),
        palette::ACCENT_INK,
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn ui_progress_bar(ui: &mut egui::Ui, percent: Option<u8>, ctx: &egui::Context) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 6.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(255), palette::BG_BASE);

    if let Some(pct) = percent {
        let fill_w = (rect.width() * (f32::from(pct) / 100.0)).max(if pct > 0 { 6.0 } else { 0.0 });
        if fill_w > 0.0 {
            let fill_rect = Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            p.rect_filled(fill_rect, CornerRadius::same(255), palette::ACCENT);
        }
    } else {
        let t = ctx.input(|i| i.time) as f32;
        let phase = (t * 0.75) % 1.0;
        let bar_w = rect.width() * 0.32;
        let start_x = rect.left() - bar_w + phase * (rect.width() + bar_w);
        let clipped = Rect::from_min_max(
            Pos2::new(start_x.max(rect.left()), rect.top()),
            Pos2::new((start_x + bar_w).min(rect.right()), rect.bottom()),
        );
        if clipped.width() > 1.0 {
            p.rect_filled(clipped, CornerRadius::same(255), palette::ACCENT);
        }
        ctx.request_repaint_after(Duration::from_millis(16));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_aspect_ratio_and_maps_guest_coordinates() {
        let bounds = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 1000.0));
        let fit = fit_aspect(bounds, 1920.0, 1080.0);
        assert!((fit.width() - 1000.0).abs() < 0.5);
        assert!((fit.height() - 562.5).abs() < 0.5);
        assert!((fit.center().y - 500.0).abs() < 0.5);

        let center = map_to_guest(fit.center(), fit, (1920, 1080));
        assert!((center.0 as i32 - 960).abs() <= 2);
        assert!((center.1 as i32 - 540).abs() <= 2);
    }

    #[test]
    fn formats_duration_cleanly() {
        assert_eq!(format_duration(Duration::from_secs(0)), "00:00");
        assert_eq!(format_duration(Duration::from_secs(65)), "01:05");
        assert_eq!(format_duration(Duration::from_secs(600)), "10:00");
    }

    #[test]
    fn localizes_shortcuts_and_boot_tips_for_current_os() {
        let meta = host_meta_key();
        assert_eq!(localize_shortcut("Super + S"), format!("{meta} + S"));
        assert!(boot_tip_for_index(0).contains(meta));
        assert!(boot_tip_for_index(1).contains(meta));
        assert!(!boot_tip_for_index(2).is_empty());
        assert!(!boot_tip_for_index(3).is_empty());
    }
}
