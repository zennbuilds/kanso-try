use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde::Serialize;

const SECTOR_SIZE: usize = 2048;

/// Keyboard layouts supported by Kanso OS Live (`kanso_installer.state.KEYBOARD_LAYOUTS`).
pub const SUPPORTED_KEYBOARDS: &[(&str, &str)] = &[
    ("us", "English (US)"),
    ("uk", "English (UK)"),
    ("de", "German (DE)"),
    ("fr", "French (FR)"),
    ("es", "Spanish (ES)"),
    ("it", "Italian (IT)"),
    ("pt", "Portuguese (PT)"),
    ("br", "Portuguese (BR)"),
    ("nl", "Dutch (NL)"),
    ("se", "Swedish (SE)"),
    ("no", "Norwegian (NO)"),
    ("dk", "Danish (DK)"),
    ("pl", "Polish (PL)"),
    ("jp", "Japanese (JP)"),
    ("us-colemak", "English (Colemak)"),
    ("us-dvorak", "English (Dvorak)"),
];

/// Normalize a keyboard layout code against supported Kanso OS layouts (falling back to `"us"`).
pub fn normalize_keyboard(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "us".to_string();
    }
    if SUPPORTED_KEYBOARDS.iter().any(|(code, _)| *code == lower) {
        return lower;
    }
    match lower.as_str() {
        "gb" | "en-gb" | "en_gb" => "uk".to_string(),
        "en" | "en-us" | "en_us" => "us".to_string(),
        "de-de" | "de_de" | "de-at" | "de_at" | "de-ch" | "de_ch" | "de-latin1" => "de".to_string(),
        "fr-fr" | "fr_fr" | "fr-be" | "fr_be" | "fr-ca" | "fr_ca" => "fr".to_string(),
        "es-es" | "es_es" | "es-mx" | "es_mx" => "es".to_string(),
        "it-it" | "it_it" => "it".to_string(),
        "pt-pt" | "pt_pt" => "pt".to_string(),
        "pt-br" | "pt_br" => "br".to_string(),
        "nl-nl" | "nl_nl" => "nl".to_string(),
        "sv" | "sv-se" | "sv_se" => "se".to_string(),
        "nb" | "nn" | "nb-no" | "nb_no" | "no-no" => "no".to_string(),
        "da" | "da-dk" | "da_dk" => "dk".to_string(),
        "pl-pl" | "pl_pl" => "pl".to_string(),
        "ja" | "ja-jp" | "ja_jp" | "jp106" => "jp".to_string(),
        "colemak" => "us-colemak".to_string(),
        "dvorak" => "us-dvorak".to_string(),
        other => {
            let base = other.split(['-', '_', '.']).next().unwrap_or("").trim();
            if SUPPORTED_KEYBOARDS.iter().any(|(code, _)| *code == base) {
                base.to_string()
            } else {
                "us".to_string()
            }
        }
    }
}

pub fn keyboard_label(code: &str) -> &'static str {
    let norm = normalize_keyboard(code);
    SUPPORTED_KEYBOARDS
        .iter()
        .find(|(c, _)| *c == norm)
        .map(|(_, label)| *label)
        .unwrap_or("English (US)")
}

#[cfg(target_os = "linux")]
fn parse_kv_file(path: &str, key: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == key {
                let cleaned = v
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim();
                if !cleaned.is_empty() {
                    return Some(cleaned.to_string());
                }
            }
        }
    }
    None
}

/// Best-effort host keyboard layout detection across Linux, Windows, and macOS.
pub fn detect_host_keyboard() -> String {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_none() {
            if let Ok(out) = Command::new("setxkbmap").arg("-query").output() {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout);
                    let mut layout: Option<String> = None;
                    let mut variant: Option<String> = None;
                    for line in text.lines() {
                        if let Some(rest) = line.strip_prefix("layout:") {
                            layout = rest.trim().split(',').next().map(|s| s.trim().to_string());
                        } else if let Some(rest) = line.strip_prefix("variant:") {
                            variant = rest.trim().split(',').next().map(|s| s.trim().to_string());
                        }
                    }
                    if let Some(l) = layout.filter(|s| !s.is_empty()) {
                        if let Some(v) = variant.filter(|s| !s.is_empty()) {
                            let combined = format!("{l}-{v}");
                            if SUPPORTED_KEYBOARDS.iter().any(|(c, _)| *c == combined) {
                                return combined;
                            }
                        }
                        return normalize_keyboard(&l);
                    }
                }
            }
        }
        if let Some(kb) = parse_kv_file("/etc/vconsole.conf", "XKBLAYOUT") {
            return normalize_keyboard(&kb);
        }
        if let Some(kb) = parse_kv_file("/etc/default/keyboard", "XKBLAYOUT") {
            return normalize_keyboard(&kb);
        }
        if let Some(kb) = parse_kv_file("/etc/vconsole.conf", "KEYMAP") {
            return normalize_keyboard(&kb);
        }
        if let Ok(out) = Command::new("localectl").arg("status").output() {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed
                        .strip_prefix("X11 Layout:")
                        .or_else(|| trimmed.strip_prefix("VC Keymap:"))
                    {
                        let first = rest.trim().split(',').next().unwrap_or("").trim();
                        if !first.is_empty() && first != "(unset)" {
                            return normalize_keyboard(first);
                        }
                    }
                }
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("powershell");
        crate::host::configure_background_command(&mut cmd);
        if let Ok(out) = cmd
            .args([
                "-NoProfile",
                "-Command",
                "(Get-WinUserLanguageList | Select-Object -First 1 -ExpandProperty LanguageTag)",
            ])
            .output()
        {
            if out.status.success() {
                let tag = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !tag.is_empty() {
                    return normalize_keyboard(&tag);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = Command::new("defaults")
            .args(["read", "-g", "AppleLocale"])
            .output()
        {
            if out.status.success() {
                let locale = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !locale.is_empty() {
                    return normalize_keyboard(&locale);
                }
            }
        }
    }

    if let Ok(lang) = std::env::var("LANG") {
        let stripped = lang.split('.').next().unwrap_or("");
        if !stripped.is_empty() && !stripped.eq_ignore_ascii_case("c") && stripped != "POSIX" {
            return normalize_keyboard(stripped);
        }
    }

    "us".to_string()
}

#[derive(Debug, Clone, Serialize)]
struct TryLiveDirective {
    mode: &'static str,
    keyboard: String,
}

fn write_both_u16(dst: &mut [u8], val: u16) {
    dst[0..2].copy_from_slice(&val.to_le_bytes());
    dst[2..4].copy_from_slice(&val.to_be_bytes());
}

fn write_both_u32(dst: &mut [u8], val: u32) {
    dst[0..4].copy_from_slice(&val.to_le_bytes());
    dst[4..8].copy_from_slice(&val.to_be_bytes());
}

fn write_str_a(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn rr_px(mode: u32, nlink: u32, uid: u32, gid: u32) -> Vec<u8> {
    let mut out = vec![0u8; 44];
    out[0] = b'P';
    out[1] = b'X';
    out[2] = 44;
    out[3] = 1;
    write_both_u32(&mut out[4..12], mode);
    write_both_u32(&mut out[12..20], nlink);
    write_both_u32(&mut out[20..28], uid);
    write_both_u32(&mut out[28..36], gid);
    write_both_u32(&mut out[36..44], 1);
    out
}

fn rr_nm(name: &str) -> Vec<u8> {
    let nb = name.as_bytes();
    let mut out = Vec::with_capacity(5 + nb.len());
    out.push(b'N');
    out.push(b'M');
    out.push((5 + nb.len()) as u8);
    out.push(1);
    out.push(0);
    out.extend_from_slice(nb);
    out
}

fn rr_sp() -> [u8; 7] {
    [b'S', b'P', 7, 1, 0xbe, 0xef, 0]
}

fn rr_er() -> Vec<u8> {
    let ext_id = b"RRIP_1991A";
    let ext_des = b"POSIX file system semantics";
    let ext_src = b"IEEE P1282";
    let total = 8 + ext_id.len() + ext_des.len() + ext_src.len();
    let mut out = Vec::with_capacity(total);
    out.push(b'E');
    out.push(b'R');
    out.push(total as u8);
    out.push(1);
    out.push(ext_id.len() as u8);
    out.push(ext_des.len() as u8);
    out.push(ext_src.len() as u8);
    out.push(1);
    out.extend_from_slice(ext_id);
    out.extend_from_slice(ext_des);
    out.extend_from_slice(ext_src);
    out
}

fn build_dir_record(lba: u32, size: u32, flags: u8, id: &[u8], system_use: &[u8]) -> Vec<u8> {
    let id_len = id.len();
    let pad_len = usize::from(id_len.is_multiple_of(2));
    let mut len = 33 + id_len + pad_len + system_use.len();
    let su_pad = usize::from(!len.is_multiple_of(2));
    len += su_pad;

    let mut rec = vec![0u8; len];
    rec[0] = len as u8;
    write_both_u32(&mut rec[2..10], lba);
    write_both_u32(&mut rec[10..18], size);
    rec[18..25].copy_from_slice(&[126, 1, 1, 0, 0, 0, 0]);
    rec[25] = flags;
    write_both_u16(&mut rec[28..32], 1);
    rec[32] = id_len as u8;
    rec[33..33 + id_len].copy_from_slice(id);
    let su_start = 33 + id_len + pad_len;
    rec[su_start..su_start + system_use.len()].copy_from_slice(system_use);
    rec
}

fn build_cidata_iso_bytes(
    volume_label: &str,
    file_name: &str,
    iso9660_name: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let path_table_le_lba: u32 = 18;
    let path_table_be_lba: u32 = 19;
    let root_dir_lba: u32 = 20;
    let file_lba: u32 = 21;
    let sectors = payload.len().div_ceil(SECTOR_SIZE).max(1) as u32;
    let total_sectors = (file_lba + sectors).max(file_lba + 1);
    let mut iso = vec![0u8; (total_sectors as usize) * SECTOR_SIZE];

    // Sector 16: Primary Volume Descriptor (ECMA-119)
    let pvd = &mut iso[16 * SECTOR_SIZE..17 * SECTOR_SIZE];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1;
    write_str_a(&mut pvd[8..40], "KANSO");
    write_str_a(&mut pvd[40..72], volume_label);
    write_both_u32(&mut pvd[80..88], total_sectors);
    write_both_u16(&mut pvd[120..124], 1);
    write_both_u16(&mut pvd[124..128], 1);
    write_both_u16(&mut pvd[128..132], SECTOR_SIZE as u16);
    write_both_u32(&mut pvd[132..140], 10);
    pvd[140..144].copy_from_slice(&path_table_le_lba.to_le_bytes());
    pvd[148..152].copy_from_slice(&path_table_be_lba.to_be_bytes());

    let root_record_pvd = build_dir_record(root_dir_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]);
    pvd[156..190].copy_from_slice(&root_record_pvd);
    write_str_a(&mut pvd[190..318], "");
    write_str_a(&mut pvd[318..446], "KANSO-TRY");
    write_str_a(&mut pvd[446..574], "KANSO-TRY");
    write_str_a(&mut pvd[574..702], "");
    pvd[813..830].copy_from_slice(b"2026010100000000\0");
    pvd[830..847].copy_from_slice(b"2026010100000000\0");
    pvd[847..864].copy_from_slice(b"0000000000000000\0");
    pvd[864..881].copy_from_slice(b"0000000000000000\0");
    pvd[881] = 1;

    // Sector 17: Volume Descriptor Set Terminator
    let term = &mut iso[17 * SECTOR_SIZE..18 * SECTOR_SIZE];
    term[0] = 0xff;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;

    // Sector 18/19: Path tables (LE/BE)
    let pt_le = &mut iso[(path_table_le_lba as usize) * SECTOR_SIZE..];
    pt_le[0] = 1;
    pt_le[2..6].copy_from_slice(&root_dir_lba.to_le_bytes());
    pt_le[6..8].copy_from_slice(&1u16.to_le_bytes());

    let pt_be = &mut iso[(path_table_be_lba as usize) * SECTOR_SIZE..];
    pt_be[0] = 1;
    pt_be[2..6].copy_from_slice(&root_dir_lba.to_be_bytes());
    pt_be[6..8].copy_from_slice(&1u16.to_be_bytes());

    // Sector 20: Root Directory with Rock Ridge SP + ER + PX + NM entries
    let mut dot_su = Vec::new();
    dot_su.extend_from_slice(&rr_sp());
    dot_su.extend_from_slice(&rr_px(0o040555, 2, 0, 0));
    dot_su.extend_from_slice(&rr_er());
    let dot_rec = build_dir_record(root_dir_lba, SECTOR_SIZE as u32, 0x02, &[0], &dot_su);
    let dotdot_rec = build_dir_record(
        root_dir_lba,
        SECTOR_SIZE as u32,
        0x02,
        &[1],
        &rr_px(0o040555, 2, 0, 0),
    );
    let mut file_su = Vec::new();
    file_su.extend_from_slice(&rr_px(0o100444, 1, 0, 0));
    file_su.extend_from_slice(&rr_nm(file_name));
    let file_rec = build_dir_record(file_lba, payload.len() as u32, 0x00, iso9660_name, &file_su);

    let root_off = (root_dir_lba as usize) * SECTOR_SIZE;
    let mut cur = root_off;
    for rec in [dot_rec, dotdot_rec, file_rec] {
        iso[cur..cur + rec.len()].copy_from_slice(&rec);
        cur += rec.len();
    }

    let data_off = (file_lba as usize) * SECTOR_SIZE;
    iso[data_off..data_off + payload.len()].copy_from_slice(payload);
    iso
}

/// Write a tiny pure-Rust `CIDATA` ISO containing `kanso-try-live` + keyboard layout
/// so Kanso OS boots straight into the Live desktop without showing the installer TUI menu.
pub fn write_try_live_cidata_iso(dest: &Path, keyboard: &str) -> Result<()> {
    let directive = TryLiveDirective {
        mode: "try_live",
        keyboard: normalize_keyboard(keyboard),
    };
    let mut payload =
        serde_json::to_vec(&directive).context("failed to serialize try-live marker")?;
    payload.push(b'\n');
    let bytes = build_cidata_iso_bytes("CIDATA", "kanso-try-live", b"KANSO_TR.;1", &payload);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dest, &bytes)
        .with_context(|| format!("failed to write try-live cidata image {}", dest.display()))?;
    Ok(())
}

/// Paths and kernel command line for bypassing the ISO bootloader via QEMU direct kernel boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectKernelBoot {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub append: String,
}

#[derive(Debug, Clone)]
struct IsoDirEntry {
    name: String,
    lba: u32,
    size: u32,
    is_dir: bool,
}

fn parse_rock_ridge_nm(su: &[u8]) -> Option<String> {
    let mut i = 0usize;
    let mut name = Vec::new();
    while i + 4 <= su.len() {
        let sig = [su[i], su[i + 1]];
        let len = usize::from(su[i + 2]);
        if len < 4 || i + len > su.len() {
            break;
        }
        if sig == *b"NM" && len > 5 {
            name.extend_from_slice(&su[i + 5..i + len]);
        }
        i += len;
    }
    if name.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&name).to_string())
    }
}

fn read_iso_dir(file: &mut File, lba: u32, size: u32) -> Option<Vec<IsoDirEntry>> {
    let mut buf = vec![0u8; size as usize];
    file.seek(SeekFrom::Start(u64::from(lba) * SECTOR_SIZE as u64))
        .ok()?;
    file.read_exact(&mut buf).ok()?;

    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let rec_len = usize::from(buf[pos]);
        if rec_len == 0 {
            let next_sector = ((pos / SECTOR_SIZE) + 1) * SECTOR_SIZE;
            if next_sector <= pos {
                break;
            }
            pos = next_sector;
            continue;
        }
        if rec_len < 34 || pos + rec_len > buf.len() {
            break;
        }
        let rec = &buf[pos..pos + rec_len];
        let ext_lba = u32::from_le_bytes([rec[2], rec[3], rec[4], rec[5]]);
        let ext_size = u32::from_le_bytes([rec[10], rec[11], rec[12], rec[13]]);
        let flags = rec[25];
        let id_len = usize::from(rec[32]);
        if 33 + id_len <= rec.len() {
            let raw_id = &rec[33..33 + id_len];
            // Skip "." (0x00) and ".." (0x01)
            if !(raw_id.len() == 1 && (raw_id[0] == 0 || raw_id[0] == 1)) {
                let su_start = 33 + id_len + usize::from(id_len.is_multiple_of(2));
                let su = if su_start < rec.len() {
                    &rec[su_start..]
                } else {
                    &[]
                };
                let name = parse_rock_ridge_nm(su).unwrap_or_else(|| {
                    let s = String::from_utf8_lossy(raw_id).to_string();
                    s.split(';').next().unwrap_or(&s).to_string()
                });
                entries.push(IsoDirEntry {
                    name,
                    lba: ext_lba,
                    size: ext_size,
                    is_dir: (flags & 0x02) != 0,
                });
            }
        }
        pos += rec_len;
    }
    Some(entries)
}

fn find_iso_entry(file: &mut File, root: &IsoDirEntry, path: &str) -> Option<IsoDirEntry> {
    let mut current = root.clone();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        if !current.is_dir {
            return None;
        }
        let children = read_iso_dir(file, current.lba, current.size)?;
        current = children
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(part))?;
    }
    Some(current)
}

fn read_iso_file_string(file: &mut File, entry: &IsoDirEntry) -> Option<String> {
    if entry.is_dir || entry.size > 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; entry.size as usize];
    file.seek(SeekFrom::Start(u64::from(entry.lba) * SECTOR_SIZE as u64))
        .ok()?;
    file.read_exact(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).to_string())
}

fn extract_iso_file(file: &mut File, entry: &IsoDirEntry, dest: &Path) -> Result<()> {
    file.seek(SeekFrom::Start(u64::from(entry.lba) * SECTOR_SIZE as u64))?;
    let mut out = File::create(dest)?;
    let mut remaining = u64::from(entry.size);
    let mut chunk = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let to_read = remaining.min(chunk.len() as u64) as usize;
        file.read_exact(&mut chunk[..to_read])?;
        out.write_all(&chunk[..to_read])?;
        remaining -= to_read as u64;
    }
    out.flush()?;
    Ok(())
}

/// Extract kernel, initrd, and default `systemd-boot` command line from a Kanso OS ISO
/// so QEMU boots straight into the Linux kernel without waiting on the bootloader menu.
/// Returns `None` cleanly for custom ISOs that lack `/loader/entries/*.conf`.
pub fn prepare_direct_kernel_boot(iso_path: &Path, cache_root: &Path) -> Option<DirectKernelBoot> {
    let meta = fs::metadata(iso_path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stamp = format!("{}:{mtime}", meta.len());

    let stem = iso_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("kanso");
    let boot_dir = cache_root.join("boot").join(stem);
    let kernel_path = boot_dir.join("vmlinuz");
    let initrd_path = boot_dir.join("initramfs");
    let cmdline_path = boot_dir.join("cmdline.txt");
    let stamp_path = boot_dir.join("stamp.txt");

    if kernel_path.is_file()
        && initrd_path.is_file()
        && cmdline_path.is_file()
        && fs::read_to_string(&stamp_path)
            .ok()
            .is_some_and(|s| s.trim() == stamp)
    {
        let append = fs::read_to_string(&cmdline_path).ok()?.trim().to_string();
        if !append.is_empty() {
            return Some(DirectKernelBoot {
                kernel: kernel_path,
                initrd: initrd_path,
                append,
            });
        }
    }

    let mut file = File::open(iso_path).ok()?;
    let mut pvd = [0u8; SECTOR_SIZE];
    file.seek(SeekFrom::Start(16 * SECTOR_SIZE as u64)).ok()?;
    file.read_exact(&mut pvd).ok()?;
    if &pvd[0..7] != b"\x01CD001\x01" {
        return None;
    }
    let root = IsoDirEntry {
        name: String::new(),
        lba: u32::from_le_bytes([pvd[158], pvd[159], pvd[160], pvd[161]]),
        size: u32::from_le_bytes([pvd[166], pvd[167], pvd[168], pvd[169]]),
        is_dir: true,
    };

    let entries_dir = find_iso_entry(&mut file, &root, "/loader/entries")?;
    let mut conf_entries: Vec<IsoDirEntry> =
        read_iso_dir(&mut file, entries_dir.lba, entries_dir.size)?
            .into_iter()
            .filter(|e| !e.is_dir && e.name.to_ascii_lowercase().ends_with(".conf"))
            .collect();
    conf_entries.sort_by(|a, b| a.name.cmp(&b.name));
    let first_conf = conf_entries.first()?;
    let conf_text = read_iso_file_string(&mut file, first_conf)?;

    let mut linux_rel: Option<String> = None;
    let mut initrd_rel: Option<String> = None;
    let mut options: Option<String> = None;
    for line in conf_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let key = parts.next().unwrap_or("");
        let val = parts.next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("linux") && !val.is_empty() {
            linux_rel = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("initrd") && !val.is_empty() {
            initrd_rel = Some(val.to_string());
        } else if key.eq_ignore_ascii_case("options") && !val.is_empty() {
            options = Some(val.to_string());
        }
    }

    let kernel_entry = find_iso_entry(&mut file, &root, &linux_rel?)?;
    let initrd_entry = find_iso_entry(&mut file, &root, &initrd_rel?)?;
    let append = options?;

    fs::create_dir_all(&boot_dir).ok()?;
    let tmp_kernel = boot_dir.join("vmlinuz.tmp");
    let tmp_initrd = boot_dir.join("initramfs.tmp");
    extract_iso_file(&mut file, &kernel_entry, &tmp_kernel).ok()?;
    extract_iso_file(&mut file, &initrd_entry, &tmp_initrd).ok()?;
    if cfg!(windows) {
        if kernel_path.exists() {
            let _ = fs::remove_file(&kernel_path);
        }
        if initrd_path.exists() {
            let _ = fs::remove_file(&initrd_path);
        }
    }
    fs::rename(&tmp_kernel, &kernel_path).ok()?;
    fs::rename(&tmp_initrd, &initrd_path).ok()?;
    fs::write(&cmdline_path, format!("{append}\n")).ok()?;
    fs::write(&stamp_path, format!("{stamp}\n")).ok()?;

    Some(DirectKernelBoot {
        kernel: kernel_path,
        initrd: initrd_path,
        append,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_keyboard_codes_and_locale_aliases() {
        assert_eq!(normalize_keyboard("us"), "us");
        assert_eq!(normalize_keyboard("DE"), "de");
        assert_eq!(normalize_keyboard("gb"), "uk");
        assert_eq!(normalize_keyboard("de_DE.UTF-8"), "de");
        assert_eq!(normalize_keyboard("pt-BR"), "br");
        assert_eq!(normalize_keyboard("sv_SE"), "se");
        assert_eq!(normalize_keyboard("ja-JP"), "jp");
        assert_eq!(normalize_keyboard("us-colemak"), "us-colemak");
        assert_eq!(normalize_keyboard("unknown-layout"), "us");
    }

    #[test]
    fn builds_valid_try_live_cidata_iso() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("try-live.iso");
        write_try_live_cidata_iso(&iso_path, "de").unwrap();

        let bytes = fs::read(&iso_path).unwrap();
        assert!(bytes.len() >= 22 * SECTOR_SIZE);
        assert_eq!(&bytes[16 * SECTOR_SIZE + 1..16 * SECTOR_SIZE + 6], b"CD001");
        let label =
            std::str::from_utf8(&bytes[16 * SECTOR_SIZE + 40..16 * SECTOR_SIZE + 46]).unwrap();
        assert_eq!(label, "CIDATA");
        assert_eq!(&bytes[17 * SECTOR_SIZE], &0xff);

        if which::which("xorriso").is_err() {
            return;
        }
        let extracted = tmp.path().join("marker.json");
        let ex = Command::new("xorriso")
            .args([
                "-osirrox",
                "on",
                "-indev",
                &iso_path.display().to_string(),
                "-extract",
                "/kanso-try-live",
                &extracted.display().to_string(),
            ])
            .output()
            .unwrap();
        assert!(ex.status.success());
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&extracted).unwrap()).unwrap();
        assert_eq!(parsed["mode"], "try_live");
        assert_eq!(parsed["keyboard"], "de");
    }

    #[test]
    fn reads_rock_ridge_iso9660_entries_and_handles_missing_loader() {
        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("try-live.iso");
        write_try_live_cidata_iso(&iso_path, "us").unwrap();

        let mut f = File::open(&iso_path).unwrap();
        let mut pvd = [0u8; SECTOR_SIZE];
        f.seek(SeekFrom::Start(16 * SECTOR_SIZE as u64)).unwrap();
        f.read_exact(&mut pvd).unwrap();
        assert_eq!(&pvd[0..7], b"\x01CD001\x01");
        let root = IsoDirEntry {
            name: String::new(),
            lba: u32::from_le_bytes([pvd[158], pvd[159], pvd[160], pvd[161]]),
            size: u32::from_le_bytes([pvd[166], pvd[167], pvd[168], pvd[169]]),
            is_dir: true,
        };
        let marker = find_iso_entry(&mut f, &root, "/kanso-try-live").unwrap();
        let text = read_iso_file_string(&mut f, &marker).unwrap();
        assert!(text.contains("try_live"));

        // An ISO without /loader/entries cleanly returns None for direct boot.
        assert!(prepare_direct_kernel_boot(&iso_path, tmp.path()).is_none());
    }

    #[test]
    fn extracts_caches_and_overwrites_direct_kernel_boot_artifacts() {
        // Pure-Rust minimal ISO9660 with /loader/entries/01-kanso.conf, /vmlinuz, /initramfs.img
        let build_bootable_iso = |kernel_bytes: &[u8],
                                  initrd_bytes: &[u8],
                                  opts: &str|
         -> Vec<u8> {
            let root_lba: u32 = 20;
            let loader_lba: u32 = 21;
            let entries_lba: u32 = 22;
            let conf_lba: u32 = 23;
            let kernel_lba: u32 = 24;
            let initrd_lba: u32 = 25;
            let total_sectors: u32 = 26;
            let mut iso = vec![0u8; (total_sectors as usize) * SECTOR_SIZE];

            let pvd = &mut iso[16 * SECTOR_SIZE..17 * SECTOR_SIZE];
            pvd[0] = 1;
            pvd[1..6].copy_from_slice(b"CD001");
            pvd[6] = 1;
            write_both_u32(&mut pvd[80..88], total_sectors);
            write_both_u16(&mut pvd[128..132], SECTOR_SIZE as u16);
            let root_pvd = build_dir_record(root_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]);
            pvd[156..190].copy_from_slice(&root_pvd);
            iso[17 * SECTOR_SIZE] = 0xff;
            iso[17 * SECTOR_SIZE + 1..17 * SECTOR_SIZE + 6].copy_from_slice(b"CD001");
            iso[17 * SECTOR_SIZE + 6] = 1;

            let conf =
                format!("title Kanso OS\nlinux /vmlinuz\ninitrd /initramfs.img\noptions {opts}\n");

            let write_dir = |iso: &mut [u8], lba: u32, recs: Vec<Vec<u8>>| {
                let mut cur = (lba as usize) * SECTOR_SIZE;
                for r in recs {
                    iso[cur..cur + r.len()].copy_from_slice(&r);
                    cur += r.len();
                }
            };

            write_dir(
                &mut iso,
                root_lba,
                vec![
                    build_dir_record(root_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]),
                    build_dir_record(root_lba, SECTOR_SIZE as u32, 0x02, &[1], &[]),
                    build_dir_record(
                        loader_lba,
                        SECTOR_SIZE as u32,
                        0x02,
                        b"LOADER",
                        &rr_nm("loader"),
                    ),
                    build_dir_record(
                        kernel_lba,
                        kernel_bytes.len() as u32,
                        0x00,
                        b"VMLINUZ.;1",
                        &rr_nm("vmlinuz"),
                    ),
                    build_dir_record(
                        initrd_lba,
                        initrd_bytes.len() as u32,
                        0x00,
                        b"INITRAMF.IMG;1",
                        &rr_nm("initramfs.img"),
                    ),
                ],
            );
            write_dir(
                &mut iso,
                loader_lba,
                vec![
                    build_dir_record(loader_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]),
                    build_dir_record(root_lba, SECTOR_SIZE as u32, 0x02, &[1], &[]),
                    build_dir_record(
                        entries_lba,
                        SECTOR_SIZE as u32,
                        0x02,
                        b"ENTRIES",
                        &rr_nm("entries"),
                    ),
                ],
            );
            write_dir(
                &mut iso,
                entries_lba,
                vec![
                    build_dir_record(entries_lba, SECTOR_SIZE as u32, 0x02, &[0], &[]),
                    build_dir_record(loader_lba, SECTOR_SIZE as u32, 0x02, &[1], &[]),
                    build_dir_record(
                        conf_lba,
                        conf.len() as u32,
                        0x00,
                        b"01_KANSO.CNF;1",
                        &rr_nm("01-kanso.conf"),
                    ),
                ],
            );

            iso[(conf_lba as usize) * SECTOR_SIZE..(conf_lba as usize) * SECTOR_SIZE + conf.len()]
                .copy_from_slice(conf.as_bytes());
            iso[(kernel_lba as usize) * SECTOR_SIZE
                ..(kernel_lba as usize) * SECTOR_SIZE + kernel_bytes.len()]
                .copy_from_slice(kernel_bytes);
            iso[(initrd_lba as usize) * SECTOR_SIZE
                ..(initrd_lba as usize) * SECTOR_SIZE + initrd_bytes.len()]
                .copy_from_slice(initrd_bytes);
            iso
        };

        let tmp = tempfile::tempdir().unwrap();
        let iso_path = tmp.path().join("kanso-os-0.1.3-x86_64.iso");
        let cache = tmp.path().join("cache");

        fs::write(
            &iso_path,
            build_bootable_iso(b"KERNEL_V1", b"INITRD_V1", "quiet splash"),
        )
        .unwrap();
        let boot1 = prepare_direct_kernel_boot(&iso_path, &cache).unwrap();
        assert_eq!(fs::read(&boot1.kernel).unwrap(), b"KERNEL_V1");
        assert_eq!(fs::read(&boot1.initrd).unwrap(), b"INITRD_V1");
        assert_eq!(boot1.append, "quiet splash");

        // Second call hits stamp cache cleanly.
        let boot_cached = prepare_direct_kernel_boot(&iso_path, &cache).unwrap();
        assert_eq!(boot_cached, boot1);

        // Replacing ISO with different size forces clean re-extraction over existing cached files.
        let mut iso_v2 = build_bootable_iso(b"KERNEL_V2_NEW", b"INITRD_V2_NEW", "quiet loglevel=3");
        iso_v2.extend_from_slice(&[0u8; 2048]);
        fs::write(&iso_path, iso_v2).unwrap();
        let boot2 = prepare_direct_kernel_boot(&iso_path, &cache).unwrap();
        assert_eq!(fs::read(&boot2.kernel).unwrap(), b"KERNEL_V2_NEW");
        assert_eq!(fs::read(&boot2.initrd).unwrap(), b"INITRD_V2_NEW");
        assert_eq!(boot2.append, "quiet loglevel=3");
    }
}
