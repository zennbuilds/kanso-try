use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use winit::keyboard::KeyCode;

const ENC_RAW: i32 = 0;
const ENC_COPY_RECT: i32 = 1;
const ENC_RICH_CURSOR: i32 = -239;
const ENC_DESKTOP_SIZE: i32 = -223;
const ENC_QEMU_EXT_KEY_EVENT: i32 = -258;
const ENC_EXTENDED_DESKTOP_SIZE: i32 = -308;

const RFB_CLIENT_SET_DESKTOP_SIZE: u8 = 251;
const RFB_CLIENT_QEMU_MSG: u8 = 255;
const RFB_CLIENT_QEMU_EXT_KEY: u8 = 0;

/// Commands dispatched from the UI thread to the RFB writer thread.
#[derive(Debug, Clone)]
pub enum RfbCommand {
    Key {
        xt_code: u32,
        keysym: u32,
        down: bool,
    },
    /// Press all XT scancodes in order, hold briefly, then release in reverse order.
    KeyCombo(Vec<u32>),
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    /// Scroll wheel pulse at `(x, y)` using RFB button mask (bit 3=up, 4=down, 5=left, 6=right).
    Scroll {
        x: u16,
        y: u16,
        buttons: u8,
        scroll_bit: u8,
    },
    SetDesktopSize {
        width: u16,
        height: u16,
    },
    Clipboard(String),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct DirtyRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootStage {
    Connecting,
    Firmware,
    KernelBoot,
    StartingDesktop,
    Ready,
}

impl BootStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Starting virtual machine...",
            Self::Firmware => "Initializing UEFI firmware...",
            Self::KernelBoot => "Booting Kanso OS kernel...",
            Self::StartingDesktop => "Starting Kanso OS desktop...",
            Self::Ready => "Ready",
        }
    }
}

#[derive(Debug, Clone)]
pub enum RfbUpdate {
    Resized {
        width: u16,
        height: u16,
        rgba: Vec<u8>,
    },
    Dirty(Vec<DirtyRect>),
    Cursor(Option<CursorImage>),
    BootStageChanged(BootStage),
    ServerClipboard(String),
    Disconnected(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesktopVisualState {
    pub non_black_ratio: f32,
    pub colorful_ratio: f32,
    pub looks_like_desktop: bool,
}

/// Analyze a sampled grid of an RGBA32 framebuffer to distinguish the colorful
/// Kanso OS desktop from black screens, monochrome UEFI/BIOS logos, or TTY boot logs.
pub fn analyze_desktop_readiness(rgba: &[u8], width: u16, height: u16) -> DesktopVisualState {
    let w = usize::from(width);
    let h = usize::from(height);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return DesktopVisualState {
            non_black_ratio: 0.0,
            colorful_ratio: 0.0,
            looks_like_desktop: false,
        };
    }

    let cols = w.min(48);
    let rows = h.min(27);
    let total = (cols * rows) as f32;
    let mut non_black = 0u32;
    let mut colorful = 0u32;

    for ry in 0..rows {
        let py = (ry * h + h / 2) / rows;
        let py = py.min(h - 1);
        for rx in 0..cols {
            let px = (rx * w + w / 2) / cols;
            let px = px.min(w - 1);
            let idx = (py * w + px) * 4;
            let r = u16::from(rgba[idx]);
            let g = u16::from(rgba[idx + 1]);
            let b = u16::from(rgba[idx + 2]);
            let sum = r + g + b;
            if sum >= 48 {
                non_black += 1;
                let max_c = r.max(g).max(b);
                let min_c = r.min(g).min(b);
                if max_c - min_c >= 14 {
                    colorful += 1;
                }
            }
        }
    }

    let non_black_ratio = non_black as f32 / total;
    let colorful_ratio = colorful as f32 / total;
    let looks_like_desktop = width >= 800 && height >= 600 && colorful_ratio >= 0.20;

    DesktopVisualState {
        non_black_ratio,
        colorful_ratio,
        looks_like_desktop,
    }
}

struct SharedState {
    connected: AtomicBool,
    desktop_ready: AtomicBool,
    supports_ext_resize: AtomicBool,
    supports_ext_key: AtomicBool,
    shutdown: AtomicBool,
    last_screen_id: AtomicU32,
    framebuffer: Mutex<(u16, u16, Vec<u8>)>,
}

/// Handle held by the UI thread for communicating with a background loopback RFB client.
pub struct RfbClient {
    cmd_tx: Sender<RfbCommand>,
    update_rx: Receiver<RfbUpdate>,
    shared: Arc<SharedState>,
    reader_thread: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
}

impl RfbClient {
    /// Connect to a loopback QEMU VNC server (`127.0.0.1:<port>`) on a background thread.
    /// Calls `wakeup` whenever new framebuffer updates, boot-stage changes, or disconnects arrive.
    pub fn connect(port: u16, wakeup: Arc<dyn Fn() + Send + Sync + 'static>) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<RfbCommand>();
        let (update_tx, update_rx) = mpsc::channel::<RfbUpdate>();
        let shared = Arc::new(SharedState {
            connected: AtomicBool::new(false),
            desktop_ready: AtomicBool::new(false),
            supports_ext_resize: AtomicBool::new(false),
            supports_ext_key: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            last_screen_id: AtomicU32::new(0),
            framebuffer: Mutex::new((0, 0, Vec::new())),
        });

        let shared_bg = Arc::clone(&shared);
        let reader_thread = thread::Builder::new()
            .name("kanso-rfb-reader".into())
            .spawn(move || {
                let emit = |upd: RfbUpdate| {
                    let _ = update_tx.send(upd);
                    wakeup();
                };
                emit(RfbUpdate::BootStageChanged(BootStage::Connecting));

                let stream = match connect_with_retry(port, &shared_bg.shutdown) {
                    Ok(s) => s,
                    Err(err) => {
                        if !shared_bg.shutdown.load(Ordering::Relaxed) {
                            emit(RfbUpdate::Disconnected(Some(format!("{err:#}"))));
                        }
                        return;
                    }
                };

                let mut reader = stream;
                let (init_w, init_h) = match perform_handshake(&mut reader) {
                    Ok(dims) => dims,
                    Err(err) => {
                        if !shared_bg.shutdown.load(Ordering::Relaxed) {
                            emit(RfbUpdate::Disconnected(Some(format!("{err:#}"))));
                        }
                        return;
                    }
                };

                let mut writer_stream = match reader.try_clone() {
                    Ok(s) => s,
                    Err(err) => {
                        emit(RfbUpdate::Disconnected(Some(format!(
                            "Failed to clone RFB socket: {err}"
                        ))));
                        return;
                    }
                };

                // Configure pixel format (little-endian RGBA32) and encodings before splitting threads.
                if let Err(err) = writer_stream
                    .write_all(&encode_set_pixel_format())
                    .and_then(|()| writer_stream.write_all(&encode_set_encodings()))
                    .and_then(|()| {
                        writer_stream
                            .write_all(&encode_fb_update_request(false, 0, 0, init_w, init_h))
                    })
                    .and_then(|()| writer_stream.flush())
                {
                    emit(RfbUpdate::Disconnected(Some(format!(
                        "RFB initialization failed: {err}"
                    ))));
                    return;
                }

                {
                    let mut fb = shared_bg.framebuffer.lock().unwrap();
                    *fb = (
                        init_w,
                        init_h,
                        vec![0u8; usize::from(init_w) * usize::from(init_h) * 4],
                    );
                }
                shared_bg.connected.store(true, Ordering::Relaxed);
                emit(RfbUpdate::BootStageChanged(BootStage::Firmware));
                emit(RfbUpdate::Resized {
                    width: init_w,
                    height: init_h,
                    rgba: vec![0u8; usize::from(init_w) * usize::from(init_h) * 4],
                });

                // Spawn dedicated writer thread so input events are never blocked by framebuffer reads.
                let shared_w = Arc::clone(&shared_bg);
                let _writer_handle = thread::Builder::new()
                    .name("kanso-rfb-writer".into())
                    .spawn(move || {
                        run_writer_loop(writer_stream, cmd_rx, shared_w);
                    });

                let reason = run_reader_loop(reader, init_w, init_h, &shared_bg, &emit);
                shared_bg.connected.store(false, Ordering::Relaxed);
                if !shared_bg.shutdown.load(Ordering::Relaxed) {
                    emit(RfbUpdate::Disconnected(reason));
                }
            })
            .ok();

        Self {
            cmd_tx,
            update_rx,
            shared,
            reader_thread,
            writer_thread: None,
        }
    }

    pub fn send(&self, cmd: RfbCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn drain_updates(&self) -> Vec<RfbUpdate> {
        let mut out = Vec::new();
        while let Ok(upd) = self.update_rx.try_recv() {
            out.push(upd);
        }
        out
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::Relaxed)
    }

    pub fn is_desktop_ready(&self) -> bool {
        self.shared.desktop_ready.load(Ordering::Relaxed)
    }

    pub fn supports_ext_resize(&self) -> bool {
        self.shared.supports_ext_resize.load(Ordering::Relaxed)
    }

    pub fn supports_ext_key(&self) -> bool {
        self.shared.supports_ext_key.load(Ordering::Relaxed)
    }

    pub fn screenshot_rgba(&self) -> Option<(u16, u16, Vec<u8>)> {
        let fb = self.shared.framebuffer.lock().ok()?;
        if fb.0 == 0 || fb.1 == 0 || fb.2.is_empty() {
            return None;
        }
        Some((fb.0, fb.1, fb.2.clone()))
    }

    pub fn close(&mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(RfbCommand::Shutdown);
        if let Some(h) = self.writer_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.reader_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RfbClient {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(RfbCommand::Shutdown);
    }
}

fn connect_with_retry(port: u16, shutdown: &AtomicBool) -> Result<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if shutdown.load(Ordering::Relaxed) {
            bail!("RFB connection cancelled");
        }
        match TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                return Ok(stream);
            }
            Err(err) => {
                if Instant::now() >= deadline {
                    bail!("Timed out connecting to VM display on 127.0.0.1:{port}: {err}");
                }
                thread::sleep(Duration::from_millis(80));
            }
        }
    }
}

fn read_exact_retry(stream: &mut TcpStream, buf: &mut [u8], shutdown: &AtomicBool) -> Result<()> {
    let mut offset = 0usize;
    while offset < buf.len() {
        if shutdown.load(Ordering::Relaxed) {
            bail!("shutdown");
        }
        match stream.read(&mut buf[offset..]) {
            Ok(0) => bail!("VM display connection closed"),
            Ok(n) => offset += n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn read_exact_handshake(stream: &mut TcpStream, buf: &mut [u8]) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.read_exact(buf)?;
    Ok(())
}

fn perform_handshake(stream: &mut TcpStream) -> Result<(u16, u16)> {
    let mut version = [0u8; 12];
    read_exact_handshake(stream, &mut version).context("Failed to read RFB protocol version")?;
    if !version.starts_with(b"RFB ") {
        bail!(
            "Unexpected RFB greeting: {:?}",
            String::from_utf8_lossy(&version)
        );
    }

    stream.write_all(b"RFB 003.008\n")?;
    stream.flush()?;

    let mut sec_count = [0u8; 1];
    read_exact_handshake(stream, &mut sec_count)?;
    if sec_count[0] == 0 {
        let mut len_buf = [0u8; 4];
        read_exact_handshake(stream, &mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut msg = vec![0u8; len.min(4096)];
        read_exact_handshake(stream, &mut msg)?;
        bail!("RFB handshake rejected: {}", String::from_utf8_lossy(&msg));
    }

    let mut sec_types = vec![0u8; usize::from(sec_count[0])];
    read_exact_handshake(stream, &mut sec_types)?;
    if !sec_types.contains(&1) {
        bail!("RFB server does not support SecurityType::None (got {sec_types:?})");
    }

    stream.write_all(&[1u8])?;
    stream.flush()?;

    let mut sec_result = [0u8; 4];
    read_exact_handshake(stream, &mut sec_result)?;
    if u32::from_be_bytes(sec_result) != 0 {
        bail!("RFB security handshake failed");
    }

    // ClientInit: shared=1
    stream.write_all(&[1u8])?;
    stream.flush()?;

    let mut init = [0u8; 24];
    read_exact_handshake(stream, &mut init)?;
    let width = u16::from_be_bytes([init[0], init[1]]);
    let height = u16::from_be_bytes([init[2], init[3]]);
    let name_len = u32::from_be_bytes([init[20], init[21], init[22], init[23]]) as usize;
    if name_len > 0 {
        let mut name_buf = vec![0u8; name_len.min(4096)];
        read_exact_handshake(stream, &mut name_buf)?;
    }

    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    Ok((width.max(1), height.max(1)))
}

fn run_writer_loop(mut stream: TcpStream, cmd_rx: Receiver<RfbCommand>, shared: Arc<SharedState>) {
    let mut last_frame_req = Instant::now();
    while !shared.shutdown.load(Ordering::Relaxed) {
        match cmd_rx.recv_timeout(Duration::from_millis(120)) {
            Ok(RfbCommand::Shutdown) => break,
            Ok(RfbCommand::Key {
                xt_code,
                keysym,
                down,
            }) => {
                let res = if shared.supports_ext_key.load(Ordering::Relaxed) {
                    stream.write_all(&encode_qemu_ext_key(down, keysym, xt_code))
                } else {
                    stream.write_all(&encode_rfb_key_event(down, keysym))
                };
                if res.and_then(|()| stream.flush()).is_err() {
                    break;
                }
            }
            Ok(RfbCommand::KeyCombo(codes)) => {
                let use_ext = shared.supports_ext_key.load(Ordering::Relaxed);
                let send_one = |s: &mut TcpStream, code: u32, down: bool| -> std::io::Result<()> {
                    let ks = xt_to_fallback_keysym(code);
                    if use_ext {
                        s.write_all(&encode_qemu_ext_key(down, ks, code))?;
                    } else {
                        s.write_all(&encode_rfb_key_event(down, ks))?;
                    }
                    s.flush()
                };
                let mut ok = true;
                for &code in &codes {
                    if send_one(&mut stream, code, true).is_err() {
                        ok = false;
                        break;
                    }
                    thread::sleep(Duration::from_millis(12));
                }
                if !ok {
                    break;
                }
                thread::sleep(Duration::from_millis(32));
                for &code in codes.iter().rev() {
                    if send_one(&mut stream, code, false).is_err() {
                        ok = false;
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if !ok {
                    break;
                }
            }
            Ok(RfbCommand::Pointer { x, y, buttons }) => {
                if stream
                    .write_all(&encode_pointer_event(x, y, buttons))
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            Ok(RfbCommand::Scroll {
                x,
                y,
                buttons,
                scroll_bit,
            }) => {
                let down = buttons | scroll_bit;
                if stream
                    .write_all(&encode_pointer_event(x, y, down))
                    .and_then(|()| stream.write_all(&encode_pointer_event(x, y, buttons)))
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            Ok(RfbCommand::SetDesktopSize { width, height }) => {
                if shared.supports_ext_resize.load(Ordering::Relaxed) {
                    let screen_id = shared.last_screen_id.load(Ordering::Relaxed);
                    let pkt = encode_set_desktop_size(screen_id, width, height);
                    if stream
                        .write_all(&pkt)
                        .and_then(|()| stream.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            }
            Ok(RfbCommand::Clipboard(text)) => {
                let bytes = text.as_bytes();
                let mut pkt = Vec::with_capacity(8 + bytes.len());
                pkt.push(6u8); // ClientCutText
                pkt.extend_from_slice(&[0u8; 3]);
                pkt.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                pkt.extend_from_slice(bytes);
                if stream
                    .write_all(&pkt)
                    .and_then(|()| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // Keep incremental updates flowing even if the server went quiet briefly.
        if last_frame_req.elapsed() >= Duration::from_millis(120) {
            let (cw, ch) = {
                let fb = shared.framebuffer.lock().unwrap();
                (fb.0, fb.1)
            };
            if cw > 0 && ch > 0 {
                let _ = stream
                    .write_all(&encode_fb_update_request(true, 0, 0, cw, ch))
                    .and_then(|()| stream.flush());
            }
            last_frame_req = Instant::now();
        }
    }
}

fn run_reader_loop(
    mut stream: TcpStream,
    mut cur_w: u16,
    mut cur_h: u16,
    shared: &Arc<SharedState>,
    emit: &impl Fn(RfbUpdate),
) -> Option<String> {
    let mut stage = BootStage::Firmware;
    let mut last_readiness_check = Instant::now() - Duration::from_secs(1);
    let mut ready_streak: u8 = 0;
    let mut saw_large_mode = false;
    let started_at = Instant::now();

    let mut req_sock = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => return Some(format!("RFB socket clone failed: {e}")),
    };

    while !shared.shutdown.load(Ordering::Relaxed) {
        let mut msg_type = [0u8; 1];
        match stream.read(&mut msg_type) {
            Ok(0) => return Some("VM display closed.".to_string()),
            Ok(_) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if stage == BootStage::StartingDesktop
                    && started_at.elapsed() >= Duration::from_secs(45)
                {
                    stage = BootStage::Ready;
                    shared.desktop_ready.store(true, Ordering::Relaxed);
                    emit(RfbUpdate::BootStageChanged(stage));
                }
                continue;
            }
            Err(e) => return Some(format!("RFB read error: {e}")),
        }

        match msg_type[0] {
            0 => {
                // FramebufferUpdate
                let mut hdr = [0u8; 3];
                if let Err(e) = read_exact_retry(&mut stream, &mut hdr, &shared.shutdown) {
                    return if shared.shutdown.load(Ordering::Relaxed) {
                        None
                    } else {
                        Some(format!("RFB update header error: {e}"))
                    };
                }
                let nrects = u16::from_be_bytes([hdr[1], hdr[2]]);
                let mut dirty_batch: Vec<DirtyRect> = Vec::new();
                let mut need_full_refresh = false;

                for _ in 0..nrects {
                    let mut rhdr = [0u8; 12];
                    if let Err(e) = read_exact_retry(&mut stream, &mut rhdr, &shared.shutdown) {
                        return if shared.shutdown.load(Ordering::Relaxed) {
                            None
                        } else {
                            Some(format!("RFB rect header error: {e}"))
                        };
                    }
                    let rx = u16::from_be_bytes([rhdr[0], rhdr[1]]);
                    let ry = u16::from_be_bytes([rhdr[2], rhdr[3]]);
                    let rw = u16::from_be_bytes([rhdr[4], rhdr[5]]);
                    let rh = u16::from_be_bytes([rhdr[6], rhdr[7]]);
                    let enc = i32::from_be_bytes([rhdr[8], rhdr[9], rhdr[10], rhdr[11]]);

                    match enc {
                        ENC_RAW => {
                            let len = usize::from(rw) * usize::from(rh) * 4;
                            let mut pixels = vec![0u8; len];
                            if let Err(e) =
                                read_exact_retry(&mut stream, &mut pixels, &shared.shutdown)
                            {
                                return if shared.shutdown.load(Ordering::Relaxed) {
                                    None
                                } else {
                                    Some(format!("RFB pixel read error: {e}"))
                                };
                            }
                            for px in pixels.as_chunks_mut::<4>().0 {
                                px[3] = 255;
                            }
                            {
                                let mut fb = shared.framebuffer.lock().unwrap();
                                let (fw, fh) = (fb.0, fb.1);
                                blit_rect(&mut fb.2, fw, fh, rx, ry, rw, rh, &pixels);
                            }
                            dirty_batch.push(DirtyRect {
                                x: rx,
                                y: ry,
                                width: rw,
                                height: rh,
                                rgba: pixels,
                            });
                        }
                        ENC_COPY_RECT => {
                            let mut src = [0u8; 4];
                            if let Err(e) =
                                read_exact_retry(&mut stream, &mut src, &shared.shutdown)
                            {
                                return Some(format!("RFB CopyRect error: {e}"));
                            }
                            let sx = u16::from_be_bytes([src[0], src[1]]);
                            let sy = u16::from_be_bytes([src[2], src[3]]);
                            let copied = {
                                let mut fb = shared.framebuffer.lock().unwrap();
                                let (fw, fh) = (fb.0, fb.1);
                                copy_rect(&mut fb.2, fw, fh, sx, sy, rx, ry, rw, rh)
                            };
                            if let Some(rgba) = copied {
                                dirty_batch.push(DirtyRect {
                                    x: rx,
                                    y: ry,
                                    width: rw,
                                    height: rh,
                                    rgba,
                                });
                            }
                        }
                        ENC_EXTENDED_DESKTOP_SIZE => {
                            shared.supports_ext_resize.store(true, Ordering::Relaxed);
                            let mut eh = [0u8; 4];
                            if let Err(e) = read_exact_retry(&mut stream, &mut eh, &shared.shutdown)
                            {
                                return Some(format!("RFB ExtendedDesktopSize error: {e}"));
                            }
                            let nscr = usize::from(eh[0]);
                            let mut sbuf = vec![0u8; nscr * 16];
                            if nscr > 0 {
                                if let Err(e) =
                                    read_exact_retry(&mut stream, &mut sbuf, &shared.shutdown)
                                {
                                    return Some(format!("RFB screen struct error: {e}"));
                                }
                                let sid = u32::from_be_bytes([sbuf[0], sbuf[1], sbuf[2], sbuf[3]]);
                                shared.last_screen_id.store(sid, Ordering::Relaxed);
                            }
                            // Note: rx == 1, ry == 4 means QEMU forwarded SetDesktopSize to virtio-gpu.
                            if (rw > 0 && rh > 0) && (rw != cur_w || rh != cur_h) {
                                cur_w = rw;
                                cur_h = rh;
                                let fresh = vec![0u8; usize::from(cur_w) * usize::from(cur_h) * 4];
                                {
                                    let mut fb = shared.framebuffer.lock().unwrap();
                                    *fb = (cur_w, cur_h, fresh.clone());
                                }
                                dirty_batch.clear();
                                emit(RfbUpdate::Resized {
                                    width: cur_w,
                                    height: cur_h,
                                    rgba: fresh,
                                });
                                need_full_refresh = true;
                                if cur_w >= 800 && cur_h >= 600 {
                                    saw_large_mode = true;
                                    if stage == BootStage::Firmware {
                                        stage = BootStage::KernelBoot;
                                        emit(RfbUpdate::BootStageChanged(stage));
                                    }
                                }
                            }
                        }
                        ENC_DESKTOP_SIZE => {
                            if rw > 0 && rh > 0 && (rw != cur_w || rh != cur_h) {
                                cur_w = rw;
                                cur_h = rh;
                                let fresh = vec![0u8; usize::from(cur_w) * usize::from(cur_h) * 4];
                                {
                                    let mut fb = shared.framebuffer.lock().unwrap();
                                    *fb = (cur_w, cur_h, fresh.clone());
                                }
                                dirty_batch.clear();
                                emit(RfbUpdate::Resized {
                                    width: cur_w,
                                    height: cur_h,
                                    rgba: fresh,
                                });
                                need_full_refresh = true;
                            }
                        }
                        ENC_QEMU_EXT_KEY_EVENT => {
                            shared.supports_ext_key.store(true, Ordering::Relaxed);
                        }
                        ENC_RICH_CURSOR => {
                            let pix_len = usize::from(rw) * usize::from(rh) * 4;
                            let mask_stride = usize::from(rw).div_ceil(8);
                            let mask_len = mask_stride * usize::from(rh);
                            let mut pixels = vec![0u8; pix_len];
                            let mut mask = vec![0u8; mask_len];
                            if let Err(e) =
                                read_exact_retry(&mut stream, &mut pixels, &shared.shutdown)
                            {
                                return Some(format!("RFB cursor pixels error: {e}"));
                            }
                            if let Err(e) =
                                read_exact_retry(&mut stream, &mut mask, &shared.shutdown)
                            {
                                return Some(format!("RFB cursor mask error: {e}"));
                            }
                            if rw == 0 || rh == 0 {
                                emit(RfbUpdate::Cursor(None));
                            } else {
                                for cy in 0..usize::from(rh) {
                                    for cx in 0..usize::from(rw) {
                                        let bit_set =
                                            (mask[cy * mask_stride + cx / 8] >> (7 - (cx % 8))) & 1;
                                        let idx = (cy * usize::from(rw) + cx) * 4;
                                        pixels[idx + 3] = if bit_set != 0 { 255 } else { 0 };
                                    }
                                }
                                emit(RfbUpdate::Cursor(Some(CursorImage {
                                    width: rw,
                                    height: rh,
                                    hot_x: rx,
                                    hot_y: ry,
                                    rgba: pixels,
                                })));
                            }
                        }
                        other => {
                            return Some(format!("Unsupported RFB encoding received: {other}"));
                        }
                    }
                }

                if !dirty_batch.is_empty() {
                    emit(RfbUpdate::Dirty(dirty_batch));
                }

                // Periodically advance the boot curtain stage by inspecting the real framebuffer.
                if stage != BootStage::Ready
                    && last_readiness_check.elapsed() >= Duration::from_millis(300)
                {
                    last_readiness_check = Instant::now();
                    let state = {
                        let fb = shared.framebuffer.lock().unwrap();
                        analyze_desktop_readiness(&fb.2, fb.0, fb.1)
                    };
                    if cur_w >= 800 && cur_h >= 600 {
                        saw_large_mode = true;
                    }
                    if state.looks_like_desktop {
                        ready_streak = ready_streak.saturating_add(1);
                        if ready_streak >= 2 {
                            stage = BootStage::Ready;
                            shared.desktop_ready.store(true, Ordering::Relaxed);
                            emit(RfbUpdate::BootStageChanged(stage));
                        } else if stage != BootStage::StartingDesktop {
                            stage = BootStage::StartingDesktop;
                            emit(RfbUpdate::BootStageChanged(stage));
                        }
                    } else {
                        ready_streak = 0;
                        let next_stage = if saw_large_mode && state.non_black_ratio > 0.02 {
                            BootStage::StartingDesktop
                        } else if saw_large_mode || started_at.elapsed() >= Duration::from_secs(5) {
                            BootStage::KernelBoot
                        } else {
                            BootStage::Firmware
                        };
                        if next_stage != stage && (next_stage as u8) > (stage as u8) {
                            stage = next_stage;
                            emit(RfbUpdate::BootStageChanged(stage));
                        }
                    }
                }

                let req = encode_fb_update_request(!need_full_refresh, 0, 0, cur_w, cur_h);
                if req_sock
                    .write_all(&req)
                    .and_then(|()| req_sock.flush())
                    .is_err()
                {
                    return Some("Failed to request next VM frame.".to_string());
                }
            }
            1 => {
                // SetColorMapEntries
                let mut hdr = [0u8; 5];
                if read_exact_retry(&mut stream, &mut hdr, &shared.shutdown).is_err() {
                    return None;
                }
                let ncolors = usize::from(u16::from_be_bytes([hdr[3], hdr[4]]));
                let mut skip = vec![0u8; ncolors * 6];
                if read_exact_retry(&mut stream, &mut skip, &shared.shutdown).is_err() {
                    return None;
                }
            }
            2 => {
                // Bell — ignore silently
            }
            3 => {
                // ServerCutText
                let mut hdr = [0u8; 7];
                if read_exact_retry(&mut stream, &mut hdr, &shared.shutdown).is_err() {
                    return None;
                }
                let len = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]) as usize;
                let mut text = vec![0u8; len.min(1024 * 1024)];
                if read_exact_retry(&mut stream, &mut text, &shared.shutdown).is_err() {
                    return None;
                }
                if let Ok(s) = String::from_utf8(text) {
                    emit(RfbUpdate::ServerClipboard(s));
                }
            }
            _ => {}
        }
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn blit_rect(dst: &mut [u8], fb_w: u16, fb_h: u16, rx: u16, ry: u16, rw: u16, rh: u16, src: &[u8]) {
    let fw = usize::from(fb_w);
    let fh = usize::from(fb_h);
    let x0 = usize::from(rx);
    let y0 = usize::from(ry);
    let w = usize::from(rw);
    let h = usize::from(rh);
    if x0 >= fw || y0 >= fh || w == 0 || h == 0 {
        return;
    }
    let copy_w = w.min(fw - x0);
    let copy_h = h.min(fh - y0);
    let row_bytes = copy_w * 4;
    let src_stride = w * 4;
    let dst_stride = fw * 4;
    for row in 0..copy_h {
        let s_off = row * src_stride;
        let d_off = (y0 + row) * dst_stride + x0 * 4;
        if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn copy_rect(
    fb: &mut [u8],
    fb_w: u16,
    fb_h: u16,
    sx: u16,
    sy: u16,
    dx: u16,
    dy: u16,
    rw: u16,
    rh: u16,
) -> Option<Vec<u8>> {
    let fw = usize::from(fb_w);
    let fh = usize::from(fb_h);
    let w = usize::from(rw)
        .min(fw.saturating_sub(usize::from(dx)))
        .min(fw.saturating_sub(usize::from(sx)));
    let h = usize::from(rh)
        .min(fh.saturating_sub(usize::from(dy)))
        .min(fh.saturating_sub(usize::from(sy)));
    if w == 0 || h == 0 {
        return None;
    }
    let mut temp = vec![0u8; w * h * 4];
    let fb_stride = fw * 4;
    let row_bytes = w * 4;
    for row in 0..h {
        let s_off = (usize::from(sy) + row) * fb_stride + usize::from(sx) * 4;
        let t_off = row * row_bytes;
        temp[t_off..t_off + row_bytes].copy_from_slice(&fb[s_off..s_off + row_bytes]);
    }
    for row in 0..h {
        let d_off = (usize::from(dy) + row) * fb_stride + usize::from(dx) * 4;
        let t_off = row * row_bytes;
        fb[d_off..d_off + row_bytes].copy_from_slice(&temp[t_off..t_off + row_bytes]);
    }
    Some(temp)
}

/// Encode RFB `SetPixelFormat` requesting 32bpp little-endian RGBA32 (`R=0, G=8, B=16`).
pub fn encode_set_pixel_format() -> [u8; 20] {
    [
        0, 0, 0, 0, // msg=0, padding
        32, 24, 0, 1, // bpp=32, depth=24, big_endian=0, true_color=1
        0, 255, 0, 255, 0, 255, // r_max, g_max, b_max = 255 (big-endian)
        0, 8, 16, // r_shift=0, g_shift=8, b_shift=16
        0, 0, 0, // padding
    ]
}

/// Encode RFB `SetEncodings` advertising Raw, CopyRect, ExtendedDesktopSize,
/// QEMUExtendedKeyEvent, and DesktopSize. Intentionally omits RichCursor so QEMU
/// composites a single cursor into the framebuffer instead of drawing duplicate cursors.
pub fn encode_set_encodings() -> Vec<u8> {
    let encs: [i32; 5] = [
        ENC_RAW,
        ENC_COPY_RECT,
        ENC_EXTENDED_DESKTOP_SIZE,
        ENC_QEMU_EXT_KEY_EVENT,
        ENC_DESKTOP_SIZE,
    ];
    let mut out = Vec::with_capacity(4 + encs.len() * 4);
    out.push(2u8); // msg=2
    out.push(0u8);
    out.extend_from_slice(&(encs.len() as u16).to_be_bytes());
    for e in encs {
        out.extend_from_slice(&e.to_be_bytes());
    }
    out
}

pub fn encode_fb_update_request(incremental: bool, x: u16, y: u16, w: u16, h: u16) -> [u8; 10] {
    let mut out = [0u8; 10];
    out[0] = 3;
    out[1] = u8::from(incremental);
    out[2..4].copy_from_slice(&x.to_be_bytes());
    out[4..6].copy_from_slice(&y.to_be_bytes());
    out[6..8].copy_from_slice(&w.to_be_bytes());
    out[8..10].copy_from_slice(&h.to_be_bytes());
    out
}

/// Encode RFC 6143 `SetDesktopSize` (msg `251`, 8-byte header + 16-byte screen record = 24 bytes).
/// Clamps width to even `640..=3840` and height to even `480..=2160`.
pub fn encode_set_desktop_size(screen_id: u32, width: u16, height: u16) -> [u8; 24] {
    let w = (width.clamp(640, 3840)) & !1;
    let h = (height.clamp(480, 2160)) & !1;
    let mut out = [0u8; 24];
    out[0] = RFB_CLIENT_SET_DESKTOP_SIZE;
    out[1] = 0;
    out[2..4].copy_from_slice(&w.to_be_bytes());
    out[4..6].copy_from_slice(&h.to_be_bytes());
    out[6] = 1; // number of screens
    out[7] = 0; // padding
    out[8..12].copy_from_slice(&screen_id.to_be_bytes());
    out[12..14].copy_from_slice(&0u16.to_be_bytes());
    out[14..16].copy_from_slice(&0u16.to_be_bytes());
    out[16..18].copy_from_slice(&w.to_be_bytes());
    out[18..20].copy_from_slice(&h.to_be_bytes());
    out[20..24].copy_from_slice(&0u32.to_be_bytes());
    out
}

/// Encode QEMU Extended Key Event (`msg 255, sub 0`, 12 bytes).
/// Extended `0xE0`-prefixed AT Set-1 scancodes MUST use `0x80 | code` (e.g. `SuperLeft = 0xDB`).
pub fn encode_qemu_ext_key(down: bool, keysym: u32, xt_code: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[0] = RFB_CLIENT_QEMU_MSG;
    out[1] = RFB_CLIENT_QEMU_EXT_KEY;
    out[2..4].copy_from_slice(&(u16::from(down)).to_be_bytes());
    out[4..8].copy_from_slice(&keysym.to_be_bytes());
    out[8..12].copy_from_slice(&xt_code.to_be_bytes());
    out
}

pub fn encode_rfb_key_event(down: bool, keysym: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[0] = 4;
    out[1] = u8::from(down);
    out[2] = 0;
    out[3] = 0;
    out[4..8].copy_from_slice(&keysym.to_be_bytes());
    out
}

pub fn encode_pointer_event(x: u16, y: u16, buttons: u8) -> [u8; 6] {
    let mut out = [0u8; 6];
    out[0] = 5;
    out[1] = buttons;
    out[2..4].copy_from_slice(&x.to_be_bytes());
    out[4..6].copy_from_slice(&y.to_be_bytes());
    out
}

/// Named XT Set-1 scancode constants (with `0x80 | code` for `0xE0`-prefixed extended keys).
pub mod xt {
    pub const ESC: u32 = 0x01;
    pub const DIGIT_1: u32 = 0x02;
    pub const DIGIT_2: u32 = 0x03;
    pub const ENTER: u32 = 0x1C;
    pub const KEY_Q: u32 = 0x10;
    pub const KEY_S: u32 = 0x1F;
    pub const KEY_P: u32 = 0x19;
    pub const COMMA: u32 = 0x33;
    pub const SUPER_L: u32 = 0xDB;
    pub const SUPER_R: u32 = 0xDC;
    pub const CTRL_R: u32 = 0x9D;
    pub const ALT_R: u32 = 0xB8;
}

/// Map a physical `winit::keyboard::KeyCode` to its QEMU RFB XT Set-1 scancode.
/// Extended `0xE0`-prefixed keys are encoded with high bit set (`0x80 | code`).
pub fn winit_keycode_to_xt(code: KeyCode) -> Option<u32> {
    Some(match code {
        KeyCode::Escape => 0x01,
        KeyCode::Digit1 => 0x02,
        KeyCode::Digit2 => 0x03,
        KeyCode::Digit3 => 0x04,
        KeyCode::Digit4 => 0x05,
        KeyCode::Digit5 => 0x06,
        KeyCode::Digit6 => 0x07,
        KeyCode::Digit7 => 0x08,
        KeyCode::Digit8 => 0x09,
        KeyCode::Digit9 => 0x0A,
        KeyCode::Digit0 => 0x0B,
        KeyCode::Minus => 0x0C,
        KeyCode::Equal => 0x0D,
        KeyCode::Backspace => 0x0E,
        KeyCode::Tab => 0x0F,
        KeyCode::KeyQ => 0x10,
        KeyCode::KeyW => 0x11,
        KeyCode::KeyE => 0x12,
        KeyCode::KeyR => 0x13,
        KeyCode::KeyT => 0x14,
        KeyCode::KeyY => 0x15,
        KeyCode::KeyU => 0x16,
        KeyCode::KeyI => 0x17,
        KeyCode::KeyO => 0x18,
        KeyCode::KeyP => 0x19,
        KeyCode::BracketLeft => 0x1A,
        KeyCode::BracketRight => 0x1B,
        KeyCode::Enter => 0x1C,
        KeyCode::ControlLeft => 0x1D,
        KeyCode::KeyA => 0x1E,
        KeyCode::KeyS => 0x1F,
        KeyCode::KeyD => 0x20,
        KeyCode::KeyF => 0x21,
        KeyCode::KeyG => 0x22,
        KeyCode::KeyH => 0x23,
        KeyCode::KeyJ => 0x24,
        KeyCode::KeyK => 0x25,
        KeyCode::KeyL => 0x26,
        KeyCode::Semicolon => 0x27,
        KeyCode::Quote => 0x28,
        KeyCode::Backquote => 0x29,
        KeyCode::ShiftLeft => 0x2A,
        KeyCode::Backslash => 0x2B,
        KeyCode::KeyZ => 0x2C,
        KeyCode::KeyX => 0x2D,
        KeyCode::KeyC => 0x2E,
        KeyCode::KeyV => 0x2F,
        KeyCode::KeyB => 0x30,
        KeyCode::KeyN => 0x31,
        KeyCode::KeyM => 0x32,
        KeyCode::Comma => 0x33,
        KeyCode::Period => 0x34,
        KeyCode::Slash => 0x35,
        KeyCode::ShiftRight => 0x36,
        KeyCode::NumpadMultiply => 0x37,
        KeyCode::AltLeft => 0x38,
        KeyCode::Space => 0x39,
        KeyCode::CapsLock => 0x3A,
        KeyCode::F1 => 0x3B,
        KeyCode::F2 => 0x3C,
        KeyCode::F3 => 0x3D,
        KeyCode::F4 => 0x3E,
        KeyCode::F5 => 0x3F,
        KeyCode::F6 => 0x40,
        KeyCode::F7 => 0x41,
        KeyCode::F8 => 0x42,
        KeyCode::F9 => 0x43,
        KeyCode::F10 => 0x44,
        KeyCode::NumLock => 0x45,
        KeyCode::ScrollLock => 0x46,
        KeyCode::Numpad7 => 0x47,
        KeyCode::Numpad8 => 0x48,
        KeyCode::Numpad9 => 0x49,
        KeyCode::NumpadSubtract => 0x4A,
        KeyCode::Numpad4 => 0x4B,
        KeyCode::Numpad5 => 0x4C,
        KeyCode::Numpad6 => 0x4D,
        KeyCode::NumpadAdd => 0x4E,
        KeyCode::Numpad1 => 0x4F,
        KeyCode::Numpad2 => 0x50,
        KeyCode::Numpad3 => 0x51,
        KeyCode::Numpad0 => 0x52,
        KeyCode::NumpadDecimal => 0x53,
        KeyCode::IntlBackslash => 0x56,
        KeyCode::F11 => 0x57,
        KeyCode::F12 => 0x58,
        // Extended 0xE0-prefixed keys (encoded with high bit set: 0x80 | code)
        KeyCode::NumpadEnter => 0x9C,
        KeyCode::ControlRight => 0x9D,
        KeyCode::NumpadDivide => 0xB5,
        KeyCode::PrintScreen => 0xB7,
        KeyCode::AltRight => 0xB8,
        KeyCode::Pause => 0xC5,
        KeyCode::Home => 0xC7,
        KeyCode::ArrowUp => 0xC8,
        KeyCode::PageUp => 0xC9,
        KeyCode::ArrowLeft => 0xCB,
        KeyCode::ArrowRight => 0xCD,
        KeyCode::End => 0xCF,
        KeyCode::ArrowDown => 0xD0,
        KeyCode::PageDown => 0xD1,
        KeyCode::Insert => 0xD2,
        KeyCode::Delete => 0xD3,
        KeyCode::SuperLeft => 0xDB,
        KeyCode::SuperRight => 0xDC,
        KeyCode::ContextMenu => 0xDD,
        _ => return None,
    })
}

/// Best-effort X11 keysym fallback for servers without QEMU Extended Key Event support.
pub fn xt_to_fallback_keysym(xt_code: u32) -> u32 {
    match xt_code {
        0x01 => 0xFF1B,        // Escape
        0x0E => 0xFF08,        // BackSpace
        0x0F => 0xFF09,        // Tab
        0x1C | 0x9C => 0xFF0D, // Return
        0x1D => 0xFFE3,        // Control_L
        0x9D => 0xFFE4,        // Control_R
        0x2A => 0xFFE1,        // Shift_L
        0x36 => 0xFFE2,        // Shift_R
        0x38 => 0xFFE9,        // Alt_L
        0xB8 => 0xFFEA,        // Alt_R
        0xDB => 0xFFEB,        // Super_L
        0xDC => 0xFFEC,        // Super_R
        0x39 => 0x0020,        // space
        0x33 => b',' as u32,
        0x02..=0x0A => b'1' as u32 + (xt_code - 0x02),
        0x0B => b'0' as u32,
        0x10 => b'q' as u32,
        0x11 => b'w' as u32,
        0x12 => b'e' as u32,
        0x13 => b'r' as u32,
        0x14 => b't' as u32,
        0x15 => b'y' as u32,
        0x16 => b'u' as u32,
        0x17 => b'i' as u32,
        0x18 => b'o' as u32,
        0x19 => b'p' as u32,
        0x1E => b'a' as u32,
        0x1F => b's' as u32,
        0x20 => b'd' as u32,
        0x21 => b'f' as u32,
        0x22 => b'g' as u32,
        0x23 => b'h' as u32,
        0x24 => b'j' as u32,
        0x25 => b'k' as u32,
        0x26 => b'l' as u32,
        0x2C => b'z' as u32,
        0x2D => b'x' as u32,
        0x2E => b'c' as u32,
        0x2F => b'v' as u32,
        0x30 => b'b' as u32,
        0x31 => b'n' as u32,
        0x32 => b'm' as u32,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn encodes_rfb_wire_packets_accurately() {
        let pf = encode_set_pixel_format();
        assert_eq!(pf.len(), 20);
        assert_eq!(pf[0], 0);
        assert_eq!(pf[4], 32); // bpp
        assert_eq!(pf[5], 24); // depth
        assert_eq!(pf[6], 0); // little-endian
        assert_eq!(pf[14], 0); // red shift
        assert_eq!(pf[15], 8); // green shift
        assert_eq!(pf[16], 16); // blue shift

        let sds = encode_set_desktop_size(7, 1441, 901);
        assert_eq!(sds.len(), 24);
        assert_eq!(sds[0], 251);
        assert_eq!(u16::from_be_bytes([sds[2], sds[3]]), 1440); // clamped even
        assert_eq!(u16::from_be_bytes([sds[4], sds[5]]), 900); // clamped even
        assert_eq!(sds[6], 1); // 1 screen
        assert_eq!(u32::from_be_bytes([sds[8], sds[9], sds[10], sds[11]]), 7);
        assert_eq!(u16::from_be_bytes([sds[16], sds[17]]), 1440);
        assert_eq!(u16::from_be_bytes([sds[18], sds[19]]), 900);

        let key = encode_qemu_ext_key(true, 0xFFEB, 0xDB);
        assert_eq!(key.len(), 12);
        assert_eq!(key[0], 255);
        assert_eq!(key[1], 0);
        assert_eq!(u16::from_be_bytes([key[2], key[3]]), 1);
        assert_eq!(u32::from_be_bytes([key[4], key[5], key[6], key[7]]), 0xFFEB);
        assert_eq!(u32::from_be_bytes([key[8], key[9], key[10], key[11]]), 0xDB);

        let ptr = encode_pointer_event(320, 240, 1);
        assert_eq!(ptr, [5, 1, 0x01, 0x40, 0x00, 0xF0]);
    }

    #[test]
    fn maps_physical_scancodes_including_extended_and_iso_keys() {
        assert_eq!(winit_keycode_to_xt(KeyCode::SuperLeft), Some(0xDB));
        assert_eq!(winit_keycode_to_xt(KeyCode::SuperRight), Some(0xDC));
        assert_eq!(winit_keycode_to_xt(KeyCode::ControlRight), Some(0x9D));
        assert_eq!(winit_keycode_to_xt(KeyCode::AltRight), Some(0xB8));
        assert_eq!(winit_keycode_to_xt(KeyCode::IntlBackslash), Some(0x56));
        assert_eq!(winit_keycode_to_xt(KeyCode::ArrowUp), Some(0xC8));
        assert_eq!(winit_keycode_to_xt(KeyCode::ArrowDown), Some(0xD0));
        assert_eq!(winit_keycode_to_xt(KeyCode::ArrowLeft), Some(0xCB));
        assert_eq!(winit_keycode_to_xt(KeyCode::ArrowRight), Some(0xCD));
        assert_eq!(winit_keycode_to_xt(KeyCode::Enter), Some(0x1C));
        assert_eq!(winit_keycode_to_xt(KeyCode::Escape), Some(0x01));
    }

    #[test]
    fn distinguishes_desktop_wallpaper_from_boot_consoles() {
        let w = 1280u16;
        let h = 720u16;
        let black = vec![0u8; usize::from(w) * usize::from(h) * 4];
        assert!(!analyze_desktop_readiness(&black, w, h).looks_like_desktop);

        // Monochrome white-on-black text (gray pixels only) -> not desktop
        let mut mono = vec![0u8; usize::from(w) * usize::from(h) * 4];
        for px in mono.as_chunks_mut::<4>().0 {
            px[0] = 200;
            px[1] = 200;
            px[2] = 200;
            px[3] = 255;
        }
        assert!(!analyze_desktop_readiness(&mono, w, h).looks_like_desktop);

        // Desktop wallpaper -> ready desktop
        let mut teal = vec![0u8; usize::from(w) * usize::from(h) * 4];
        for px in teal.as_chunks_mut::<4>().0 {
            px[0] = 24;
            px[1] = 88;
            px[2] = 96;
            px[3] = 255;
        }
        let state = analyze_desktop_readiness(&teal, w, h);
        assert!(state.looks_like_desktop);
        assert!(state.colorful_ratio > 0.9);
    }

    #[test]
    fn roundtrips_full_rfb_session_with_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let got_key = Arc::new(AtomicBool::new(false));
        let got_resize = Arc::new(AtomicBool::new(false));
        let got_key_s = Arc::clone(&got_key);
        let got_resize_s = Arc::clone(&got_resize);

        let server = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"RFB 003.008\n").unwrap();
            let mut ver = [0u8; 12];
            s.read_exact(&mut ver).unwrap();
            assert_eq!(&ver, b"RFB 003.008\n");
            s.write_all(&[1, 1]).unwrap(); // 1 security type: None
            let mut sec_pick = [0u8; 1];
            s.read_exact(&mut sec_pick).unwrap();
            assert_eq!(sec_pick[0], 1);
            s.write_all(&0u32.to_be_bytes()).unwrap(); // Auth OK
            let mut shared = [0u8; 1];
            s.read_exact(&mut shared).unwrap();

            // ServerInit: 4x4, dummy pixel format, name "mock"
            let mut init = vec![0u8; 24 + 4];
            init[0..2].copy_from_slice(&4u16.to_be_bytes());
            init[2..4].copy_from_slice(&4u16.to_be_bytes());
            init[20..24].copy_from_slice(&4u32.to_be_bytes());
            init[24..28].copy_from_slice(b"mock");
            s.write_all(&init).unwrap();

            // Read SetPixelFormat (20), SetEncodings (4 + 20), FBUpdateReq (10)
            let mut pf = [0u8; 20];
            s.read_exact(&mut pf).unwrap();
            let mut enc_hdr = [0u8; 4];
            s.read_exact(&mut enc_hdr).unwrap();
            let nenc = u16::from_be_bytes([enc_hdr[2], enc_hdr[3]]) as usize;
            let mut encs = vec![0u8; nenc * 4];
            s.read_exact(&mut encs).unwrap();
            let mut fb_req = [0u8; 10];
            s.read_exact(&mut fb_req).unwrap();

            // Send ExtendedDesktopSize + QEMUExtendedKeyEvent + 2x2 Raw rect + 2x2 CopyRect
            let mut msg = Vec::new();
            msg.extend_from_slice(&[0, 0]);
            msg.extend_from_slice(&4u16.to_be_bytes());
            // Rect 1: QEMUExtendedKeyEvent
            msg.extend_from_slice(&[0; 8]);
            msg.extend_from_slice(&ENC_QEMU_EXT_KEY_EVENT.to_be_bytes());
            // Rect 2: ExtendedDesktopSize (4x4, 1 screen id=9)
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&4u16.to_be_bytes());
            msg.extend_from_slice(&4u16.to_be_bytes());
            msg.extend_from_slice(&ENC_EXTENDED_DESKTOP_SIZE.to_be_bytes());
            msg.extend_from_slice(&[1, 0, 0, 0]);
            msg.extend_from_slice(&9u32.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&4u16.to_be_bytes());
            msg.extend_from_slice(&4u16.to_be_bytes());
            msg.extend_from_slice(&0u32.to_be_bytes());
            // Rect 3: Raw 2x2 at (0,0)
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&ENC_RAW.to_be_bytes());
            for _ in 0..4 {
                msg.extend_from_slice(&[10, 20, 30, 0]);
            }
            // Rect 4: CopyRect 2x2 from (0,0) to (2,2)
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&2u16.to_be_bytes());
            msg.extend_from_slice(&ENC_COPY_RECT.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            msg.extend_from_slice(&0u16.to_be_bytes());
            s.write_all(&msg).unwrap();
            s.flush().unwrap();

            // Wait for client QEMUExtendedKeyEvent and SetDesktopSize
            for _ in 0..8 {
                let mut m = [0u8; 1];
                if s.read_exact(&mut m).is_err() {
                    break;
                }
                match m[0] {
                    3 => {
                        let mut rest = [0u8; 9];
                        let _ = s.read_exact(&mut rest);
                    }
                    255 => {
                        let mut rest = [0u8; 11];
                        s.read_exact(&mut rest).unwrap();
                        let xt = u32::from_be_bytes([rest[7], rest[8], rest[9], rest[10]]);
                        assert_eq!(xt, 0xDB);
                        got_key_s.store(true, Ordering::Relaxed);
                    }
                    251 => {
                        let mut rest = [0u8; 23];
                        s.read_exact(&mut rest).unwrap();
                        let sid = u32::from_be_bytes([rest[7], rest[8], rest[9], rest[10]]);
                        assert_eq!(sid, 9);
                        got_resize_s.store(true, Ordering::Relaxed);
                        break;
                    }
                    _ => break,
                }
            }
        });

        let mut client = RfbClient::connect(port, Arc::new(|| {}));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut sent_cmds = false;
        while Instant::now() < deadline {
            let _ = client.drain_updates();
            if client.supports_ext_key() && client.supports_ext_resize() && !sent_cmds {
                client.send(RfbCommand::Key {
                    xt_code: xt::SUPER_L,
                    keysym: 0xFFEB,
                    down: true,
                });
                client.send(RfbCommand::SetDesktopSize {
                    width: 1280,
                    height: 720,
                });
                sent_cmds = true;
            }
            if got_key.load(Ordering::Relaxed) && got_resize.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let shot = client.screenshot_rgba().unwrap();
        assert_eq!((shot.0, shot.1), (4, 4));
        // (2,2) received CopyRect of (0,0) = [10,20,30,255]
        let idx = (2 * 4 + 2) * 4;
        assert_eq!(&shot.2[idx..idx + 4], &[10, 20, 30, 255]);
        assert!(got_key.load(Ordering::Relaxed));
        assert!(got_resize.load(Ordering::Relaxed));
        client.close();
        let _ = server.join();
    }
}
