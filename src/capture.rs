use std::sync::mpsc::Sender;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    WaylandInhibit,
    WindowsHook,
    MacOsDirect,
    Fallback,
}

/// Detaches the console window on Windows when double-clicked directly from Explorer
/// (i.e. when this process is the sole owner of the console).
pub fn detach_console_if_standalone() {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetConsoleProcessList(lpdw_process_list: *mut u32, dw_process_count: u32) -> u32;
            fn FreeConsole() -> i32;
        }
        unsafe {
            let mut pids = [0u32; 2];
            let count = GetConsoleProcessList(pids.as_mut_ptr(), 2);
            if count == 1 {
                let _ = FreeConsole();
            }
        }
    }
}

/// Cross-platform OS-level keyboard & `Super`-key capture controller.
///
/// - **Linux Wayland**: uses `zwp_keyboard_shortcuts_inhibit_manager_v1` so `Super`
///   and Hyprland shortcuts go directly to Kanso OS instead of the host compositor.
/// - **Windows**: uses a foreground-scoped `WH_KEYBOARD_LL` hook to intercept `VK_LWIN`/`VK_RWIN`.
/// - **macOS**: works with `EventLoopBuilderExtMacOS::with_default_menu(false)` so `Cmd` shortcuts
///   route directly to Kanso OS as `Super` shortcuts.
pub struct KeyboardCapture {
    backend: CaptureBackend,
    active: bool,
    #[cfg(target_os = "linux")]
    wayland: Option<linux::WaylandInhibitor>,
    #[cfg(target_os = "windows")]
    windows: Option<windows_impl::WinKeyHook>,
}

impl KeyboardCapture {
    pub fn new(
        window: &winit::window::Window,
        key_tx: Option<Sender<(u32, bool)>>,
        wakeup: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
    ) -> Self {
        #[cfg(target_os = "linux")]
        {
            let _ = (key_tx, wakeup);
            let wayland = linux::WaylandInhibitor::try_new(window);
            let backend = if wayland.is_some() {
                CaptureBackend::WaylandInhibit
            } else {
                CaptureBackend::Fallback
            };
            Self {
                backend,
                active: false,
                wayland,
            }
        }
        #[cfg(target_os = "windows")]
        {
            let windows = windows_impl::WinKeyHook::try_new(window, key_tx, wakeup);
            let backend = if windows.is_some() {
                CaptureBackend::WindowsHook
            } else {
                CaptureBackend::Fallback
            };
            Self {
                backend,
                active: false,
                windows,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (window, key_tx, wakeup);
            Self {
                backend: CaptureBackend::MacOsDirect,
                active: false,
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = (window, key_tx, wakeup);
            Self {
                backend: CaptureBackend::Fallback,
                active: false,
            }
        }
    }

    pub fn backend(&self) -> CaptureBackend {
        self.backend
    }

    pub fn is_active(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            if let Some(ref w) = self.windows {
                return w.is_active();
            }
        }
        self.active
    }

    pub fn set_active(&mut self, active: bool) {
        if self.active == active {
            #[cfg(target_os = "windows")]
            if let Some(ref w) = self.windows {
                w.set_active(active);
            }
            return;
        }
        self.active = active;

        #[cfg(target_os = "linux")]
        if let Some(ref mut wl) = self.wayland {
            wl.set_active(active);
        }

        #[cfg(target_os = "windows")]
        if let Some(ref w) = self.windows {
            w.set_active(active);
        }
    }

    pub fn release_hint(&self) -> &'static str {
        "Right Ctrl"
    }

    pub fn status_tooltip(&self) -> &'static str {
        match self.backend {
            CaptureBackend::WaylandInhibit => {
                "Super and desktop shortcuts go to Kanso OS while active. Press Right Ctrl to release."
            }
            CaptureBackend::WindowsHook => {
                "Windows key goes to Kanso OS while active. Press Right Ctrl to release."
            }
            CaptureBackend::MacOsDirect => {
                "Command shortcuts go to Kanso OS while active. Press Right Ctrl to release."
            }
            CaptureBackend::Fallback => "Press Right Ctrl to release keyboard focus.",
        }
    }
}

impl Drop for KeyboardCapture {
    fn drop(&mut self) {
        self.set_active(false);
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use wayland_backend::sys::client::{Backend, ObjectId};
    use wayland_client::protocol::wl_registry::WlRegistry;
    use wayland_client::protocol::wl_seat::WlSeat;
    use wayland_client::protocol::wl_surface::WlSurface;
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    };

    #[derive(Default)]
    struct InhibitState {
        seat: Option<WlSeat>,
        manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    }

    impl Dispatch<WlRegistry, ()> for InhibitState {
        fn event(
            state: &mut Self,
            registry: &WlRegistry,
            event: wayland_client::protocol::wl_registry::Event,
            _data: &(),
            _conn: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wayland_client::protocol::wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                if interface == "wl_seat" && state.seat.is_none() {
                    let seat = registry.bind::<WlSeat, _, _>(name, version.min(1), qh, ());
                    state.seat = Some(seat);
                } else if interface == "zwp_keyboard_shortcuts_inhibit_manager_v1"
                    && state.manager.is_none()
                {
                    let mgr = registry.bind::<ZwpKeyboardShortcutsInhibitManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    );
                    state.manager = Some(mgr);
                }
            }
        }
    }

    impl Dispatch<WlSeat, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &WlSeat,
            _event: wayland_client::protocol::wl_seat::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &ZwpKeyboardShortcutsInhibitManagerV1,
            _event: wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &ZwpKeyboardShortcutsInhibitorV1,
            _event: wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    pub struct WaylandInhibitor {
        conn: Connection,
        queue: EventQueue<InhibitState>,
        state: InhibitState,
        surface: WlSurface,
        inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    }

    impl WaylandInhibitor {
        pub fn try_new(window: &winit::window::Window) -> Option<Self> {
            let RawDisplayHandle::Wayland(display_handle) = window.display_handle().ok()?.as_raw()
            else {
                return None;
            };
            let RawWindowHandle::Wayland(window_handle) = window.window_handle().ok()?.as_raw()
            else {
                return None;
            };

            let backend =
                unsafe { Backend::from_foreign_display(display_handle.display.as_ptr().cast()) };
            let conn = Connection::from_backend(backend);

            let surface_id = unsafe {
                ObjectId::from_ptr(
                    WlSurface::interface(),
                    window_handle.surface.as_ptr().cast(),
                )
            }
            .ok()?;
            let surface = WlSurface::from_id(&conn, surface_id).ok()?;

            let mut queue = conn.new_event_queue::<InhibitState>();
            let qh = queue.handle();
            let display = conn.display();
            let _registry = display.get_registry(&qh, ());
            let mut state = InhibitState::default();
            if queue.roundtrip(&mut state).is_err() {
                return None;
            }
            if state.seat.is_none() || state.manager.is_none() {
                return None;
            }

            Some(Self {
                conn,
                queue,
                state,
                surface,
                inhibitor: None,
            })
        }

        pub fn set_active(&mut self, active: bool) {
            if active {
                if self.inhibitor.is_none() {
                    if let (Some(ref manager), Some(ref seat)) =
                        (&self.state.manager, &self.state.seat)
                    {
                        let qh = self.queue.handle();
                        let inh = manager.inhibit_shortcuts(&self.surface, seat, &qh, ());
                        self.inhibitor = Some(inh);
                        let _ = self.conn.flush();
                    }
                }
            } else if let Some(inh) = self.inhibitor.take() {
                inh.destroy();
                let _ = self.conn.flush();
            }
        }
    }

    impl Drop for WaylandInhibitor {
        fn drop(&mut self) {
            self.set_active(false);
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};

    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    const WH_KEYBOARD_LL: i32 = 13;
    const WM_KEYDOWN: usize = 0x0100;
    const WM_KEYUP: usize = 0x0101;
    const WM_SYSKEYDOWN: usize = 0x0104;
    const WM_SYSKEYUP: usize = 0x0105;
    const VK_LWIN: u32 = 0x5B;
    const VK_RWIN: u32 = 0x5C;

    #[repr(C)]
    struct KbdLlHookStruct {
        vk_code: u32,
        scan_code: u32,
        flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;
    type WakeupFn = Arc<dyn Fn() + Send + Sync + 'static>;

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: HookProc,
            hmod: *mut c_void,
            dw_thread_id: u32,
        ) -> *mut c_void;
        fn UnhookWindowsHookEx(hhk: *mut c_void) -> i32;
        fn CallNextHookEx(hhk: *mut c_void, n_code: i32, w_param: usize, l_param: isize) -> isize;
        fn GetForegroundWindow() -> *mut c_void;
    }

    static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
    static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
    static LWIN_SWALLOWED: AtomicBool = AtomicBool::new(false);
    static RWIN_SWALLOWED: AtomicBool = AtomicBool::new(false);
    static KEY_TX: Mutex<Option<Sender<(u32, bool)>>> = Mutex::new(None);
    static WAKEUP: Mutex<Option<WakeupFn>> = Mutex::new(None);

    unsafe extern "system" fn ll_keyboard_proc(
        n_code: i32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        if n_code >= 0 {
            let info = &*(l_param as *const KbdLlHookStruct);
            let is_down = matches!(w_param, WM_KEYDOWN | WM_SYSKEYDOWN);
            let is_up = matches!(w_param, WM_KEYUP | WM_SYSKEYUP);
            if (is_down || is_up) && (info.vk_code == VK_LWIN || info.vk_code == VK_RWIN) {
                let swallowed_flag = if info.vk_code == VK_LWIN {
                    &LWIN_SWALLOWED
                } else {
                    &RWIN_SWALLOWED
                };
                let target = TARGET_HWND.load(Ordering::Relaxed);
                let active_for_target = CAPTURE_ACTIVE.load(Ordering::Relaxed)
                    && target != 0
                    && (GetForegroundWindow() as isize) == target;

                if active_for_target {
                    swallowed_flag.store(is_down, Ordering::Relaxed);
                    let xt_code = if info.vk_code == VK_LWIN { 0xDB } else { 0xDC };
                    if let Ok(guard) = KEY_TX.lock() {
                        if let Some(ref tx) = *guard {
                            let _ = tx.send((xt_code, is_down));
                        }
                    }
                    if let Ok(guard) = WAKEUP.lock() {
                        if let Some(ref wake) = *guard {
                            wake();
                        }
                    }
                    return 1;
                }

                // Swallow orphan Win key-up if capture paused while Win was held,
                // preventing Windows from unexpectedly opening the Start Menu.
                if is_up && swallowed_flag.swap(false, Ordering::Relaxed) {
                    return 1;
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), n_code, w_param, l_param)
    }

    pub struct WinKeyHook {
        hook: *mut c_void,
    }

    impl WinKeyHook {
        pub fn try_new(
            window: &winit::window::Window,
            key_tx: Option<Sender<(u32, bool)>>,
            wakeup: Option<WakeupFn>,
        ) -> Option<Self> {
            let RawWindowHandle::Win32(h) = window.window_handle().ok()?.as_raw() else {
                return None;
            };
            TARGET_HWND.store(h.hwnd.get(), Ordering::Relaxed);
            CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
            LWIN_SWALLOWED.store(false, Ordering::Relaxed);
            RWIN_SWALLOWED.store(false, Ordering::Relaxed);
            if let Ok(mut guard) = KEY_TX.lock() {
                *guard = key_tx;
            }
            if let Ok(mut guard) = WAKEUP.lock() {
                *guard = wakeup;
            }
            let hook = unsafe {
                SetWindowsHookExW(WH_KEYBOARD_LL, ll_keyboard_proc, std::ptr::null_mut(), 0)
            };
            if hook.is_null() {
                return None;
            }
            Some(Self { hook })
        }

        pub fn is_active(&self) -> bool {
            CAPTURE_ACTIVE.load(Ordering::Relaxed)
        }

        pub fn set_active(&self, active: bool) {
            CAPTURE_ACTIVE.store(active, Ordering::Relaxed);
        }
    }

    impl Drop for WinKeyHook {
        fn drop(&mut self) {
            CAPTURE_ACTIVE.store(false, Ordering::Relaxed);
            LWIN_SWALLOWED.store(false, Ordering::Relaxed);
            RWIN_SWALLOWED.store(false, Ordering::Relaxed);
            TARGET_HWND.store(0, Ordering::Relaxed);
            if let Ok(mut guard) = KEY_TX.lock() {
                *guard = None;
            }
            if let Ok(mut guard) = WAKEUP.lock() {
                *guard = None;
            }
            if !self.hook.is_null() {
                unsafe {
                    let _ = UnhookWindowsHookEx(self.hook);
                }
                self.hook = std::ptr::null_mut();
            }
        }
    }
}
