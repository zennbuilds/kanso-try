# Kanso Try

Try [Kanso OS](https://github.com/zennbuilds/kanso-os) live in a **native window** on **Linux, Windows, and macOS** — with zero changes to your PC.

![Kanso Try running Kanso OS Live](assets/live-desktop.png)

<details>
<summary>Launcher &amp; Setup Screen</summary>

![Try Kanso OS launcher window](assets/welcome.png)

</details>

## Quick Start

Linux / macOS:
```bash
curl -fsSL https://raw.githubusercontent.com/zennbuilds/kanso-try/main/try.sh | bash
```

Windows (PowerShell):
```powershell
irm https://raw.githubusercontent.com/zennbuilds/kanso-try/main/try.ps1 | iex
```

From a local checkout (requires Rust):
```bash
KANSO_TRY_FROM_SOURCE=1 ./try.sh
```

## What You Get

- **One native window** — Built-in 60 FPS live display powered by OpenGL + `egui`, with native window resizing and fullscreen support.
- **Desktop shortcuts work out of the box** — `Super` shortcuts (`Super`, `Super+S`, `Super+Enter`, etc.) are routed directly to Kanso OS while the window is focused on Linux, Windows, and macOS. Press **`Right Ctrl`** (or **`Shift + Escape`**) anytime to return keyboard focus to your desktop.
- **Clean boot screen** — Shows live boot progress and quick tips while Kanso OS starts, with an option to view the boot console.
- **Minimal HUD & quick shortcuts** — Floating shortcuts palette with one-click triggers, resolution presets (`Auto-fit` / `1920×1080` / `1440×900` / `1280×720`), PNG screenshots, fullscreen (`F11`), restart, and power off.
- **Native audio & hardware acceleration** — PipeWire/PulseAudio/ALSA on Linux, DirectSound/SDL on Windows, CoreAudio on macOS; KVM, WHPX, HVF, and multi-threaded emulation (MTTCG) on Apple Silicon.
- **Clean uninstall** — Removes the cached ISO, config, binary, Windows PATH entry, and optionally any QEMU packages installed by `kanso-try`.

## Platform Support

| Platform | Experience |
| --- | --- |
| **Linux** (`x86_64` / `aarch64`) | Native Wayland & X11 window · Hardware-accelerated on `x86_64` via **KVM** |
| **Windows** (`x86_64`) | Native Win32 window (no stray console) · Hardware-accelerated via **WHPX** (1-click enable prompt if off) |
| **macOS — Intel** (`x86_64`) | Native Cocoa window · Hardware-accelerated via **HVF** |
| **macOS — Apple Silicon** (`aarch64`) | Native Cocoa window · Multi-threaded emulation (**MTTCG**) |

## Commands

```bash
kanso-try                  # Open the native Try Kanso OS window
kanso-try start            # Launch straight into Kanso OS Live (--keyboard de, --fullscreen, --iso <path>)
kanso-try doctor           # Check QEMU, OVMF, acceleration, audio backend, and cached ISO
kanso-try --cli            # Terminal launcher
kanso-try uninstall        # Cleanly remove kanso-try, cached ISO, PATH entry, and optionally installed tools
```

## License

MIT
