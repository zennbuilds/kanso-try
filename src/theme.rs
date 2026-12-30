use egui::{
    Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, Id, Painter, Pos2,
    Rect, Stroke, TextureHandle, TextureOptions, Vec2,
};
use std::sync::Arc;

/// Properly premultiply unmultiplied sRGBA channels into an `egui::Color32`.
pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    let r = ((r as u16 * a as u16 + 127) / 255) as u8;
    let g = ((g as u16 * a as u16 + 127) / 255) as u8;
    let b = ((b as u16 * a as u16 + 127) / 255) as u8;
    Color32::from_rgba_premultiplied(r, g, b, a)
}

/// Neutral, theme-agnostic dark studio design tokens.
pub mod palette {
    use super::rgba;
    use egui::Color32;

    pub const BG_DEEP: Color32 = Color32::from_rgb(0x0B, 0x0E, 0x14);
    pub const BG_BASE: Color32 = Color32::from_rgb(0x0F, 0x14, 0x1D);
    pub const SURFACE: Color32 = Color32::from_rgb(0x14, 0x1A, 0x24);
    pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x1B, 0x23, 0x31);
    pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0x24, 0x2E, 0x40);
    pub const GHOST_HOVER: Color32 = rgba(255, 255, 255, 18);
    pub const BORDER: Color32 = rgba(255, 255, 255, 18);
    pub const BORDER_STRONG: Color32 = rgba(255, 255, 255, 34);
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xF1, 0xF5, 0xFB);
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8E, 0x99, 0xAD);
    pub const TEXT_DIM: Color32 = Color32::from_rgb(0x5E, 0x69, 0x7D);
    pub const ACCENT: Color32 = Color32::from_rgb(0x62, 0xD6, 0xF5);
    pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x82, 0xE2, 0xFA);
    pub const ACCENT_INK: Color32 = Color32::from_rgb(0x07, 0x13, 0x1C);
    pub const ACCENT_SOFT: Color32 = rgba(98, 214, 245, 28);
    pub const ACCENT_BORDER: Color32 = rgba(98, 214, 245, 90);
    pub const BLUE: Color32 = Color32::from_rgb(0x78, 0xB9, 0xFF);
    pub const GREEN: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);
    pub const GREEN_SOFT: Color32 = rgba(74, 222, 128, 22);
    pub const AMBER: Color32 = Color32::from_rgb(0xF5, 0xC4, 0x51);
    pub const AMBER_BG: Color32 = rgba(245, 196, 81, 24);
    pub const CORAL: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);
    pub const CORAL_BG: Color32 = rgba(248, 113, 113, 24);
    pub const HUD_BG: Color32 = rgba(15, 20, 29, 244);
}

pub fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let [r, g, b, _] = color.to_srgba_unmultiplied();
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

pub fn apply_theme(ctx: &egui::Context) {
    install_system_fonts(ctx);

    let mut style = (*ctx.style()).clone();
    let mut visuals = egui::Visuals::dark();

    visuals.panel_fill = palette::BG_DEEP;
    visuals.window_fill = palette::SURFACE;
    visuals.faint_bg_color = palette::BG_BASE;
    visuals.extreme_bg_color = palette::BG_DEEP;
    visuals.code_bg_color = palette::BG_BASE;
    visuals.window_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    visuals.window_corner_radius = CornerRadius::same(14);
    visuals.menu_corner_radius = CornerRadius::same(10);
    visuals.window_shadow = egui::Shadow {
        offset: [0, 12],
        blur: 32,
        spread: 0,
        color: rgba(0, 0, 0, 120),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: rgba(0, 0, 0, 110),
    };
    visuals.override_text_color = Some(palette::TEXT_PRIMARY);
    visuals.selection.bg_fill = palette::ACCENT_SOFT;
    visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_BORDER);
    visuals.hyperlink_color = palette::ACCENT;
    visuals.warn_fg_color = palette::AMBER;
    visuals.error_fg_color = palette::CORAL;

    let round_btn = CornerRadius::same(8);
    visuals.widgets.noninteractive.bg_fill = palette::SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(10);

    visuals.widgets.inactive.bg_fill = palette::SURFACE_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = palette::SURFACE_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = round_btn;

    visuals.widgets.hovered.bg_fill = palette::SURFACE_HOVER;
    visuals.widgets.hovered.weak_bg_fill = palette::SURFACE_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = round_btn;

    visuals.widgets.active.bg_fill = palette::ACCENT_SOFT;
    visuals.widgets.active.weak_bg_fill = palette::ACCENT_SOFT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_BORDER);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
    visuals.widgets.active.corner_radius = round_btn;

    visuals.widgets.open.bg_fill = palette::SURFACE_HOVER;
    visuals.widgets.open.weak_bg_fill = palette::GHOST_HOVER;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    visuals.widgets.open.corner_radius = round_btn;

    style.visuals = visuals;
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.window_margin = egui::Margin::same(18);
    style.spacing.menu_margin = egui::Margin::same(6);
    style.animation_time = 0.14;
    ctx.set_style(style);
}

fn install_system_fonts(ctx: &egui::Context) {
    let mut defs = FontDefinitions::default();

    let sans_candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/Library/Fonts/Inter.ttf",
        ]
    } else if cfg!(target_os = "windows") {
        &[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\calibri.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/inter/InterVariable.ttf",
            "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    };

    for path in sans_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            defs.font_data.insert(
                "kanso_sans".to_string(),
                Arc::new(FontData::from_owned(bytes)),
            );
            defs.families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, "kanso_sans".to_string());
            break;
        }
    }

    let mono_candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/SFNSMono.ttf",
            "/System/Library/Fonts/Menlo.ttc",
        ]
    } else if cfg!(target_os = "windows") {
        &[
            r"C:\Windows\Fonts\CascadiaMono.ttf",
            r"C:\Windows\Fonts\consola.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
            "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
            "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
            "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf",
            "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        ]
    };

    for path in mono_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            defs.font_data.insert(
                "kanso_mono".to_string(),
                Arc::new(FontData::from_owned(bytes)),
            );
            defs.families
                .entry(FontFamily::Monospace)
                .or_default()
                .insert(0, "kanso_mono".to_string());
            break;
        }
    }

    ctx.set_fonts(defs);
}

// Normalized coordinates from `kanso-os/assets/brand/kanso-logo-glass.svg` (512x512 viewBox).
const PILLAR_POLY: [(f32, f32); 4] = [
    (72.0 / 512.0, 72.0 / 512.0),
    (172.0 / 512.0, 72.0 / 512.0),
    (172.0 / 512.0, 440.0 / 512.0),
    (72.0 / 512.0, 440.0 / 512.0),
];
const UPPER_POLY: [(f32, f32); 3] = [
    (204.0 / 512.0, 72.0 / 512.0),
    (440.0 / 512.0, 72.0 / 512.0),
    (204.0 / 512.0, 308.0 / 512.0),
];
const LOWER_POLY: [(f32, f32); 5] = [
    (310.0 / 512.0, 244.0 / 512.0),
    (440.0 / 512.0, 374.0 / 512.0),
    (440.0 / 512.0, 440.0 / 512.0),
    (336.0 / 512.0, 440.0 / 512.0),
    (225.0 / 512.0, 329.0 / 512.0),
];

/// Paint the 3-polygon Kanso emblem inside a refined neutral obsidian tile.
pub fn paint_kanso_logo(painter: &Painter, rect: Rect, alpha: f32) {
    let rounding = (rect.width() * 0.24).round() as u8;
    let bg = with_alpha(Color32::from_rgb(0x12, 0x19, 0x25), alpha);
    let border = with_alpha(Color32::WHITE, alpha * (26.0 / 255.0));

    painter.rect_filled(rect, CornerRadius::same(rounding), bg);
    painter.rect_stroke(
        rect,
        CornerRadius::same(rounding),
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );

    let pad = rect.width() * 0.14;
    let inner = rect.shrink(pad);
    let map = |p: (f32, f32)| -> Pos2 {
        Pos2::new(
            inner.left() + p.0 * inner.width(),
            inner.top() + p.1 * inner.height(),
        )
    };

    painter.add(egui::Shape::convex_polygon(
        PILLAR_POLY.into_iter().map(map).collect(),
        with_alpha(Color32::from_rgb(0xEF, 0xF7, 0xFC), alpha),
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        UPPER_POLY.into_iter().map(map).collect(),
        with_alpha(Color32::from_rgb(0x7E, 0xD8, 0xF4), alpha),
        Stroke::NONE,
    ));
    painter.add(egui::Shape::convex_polygon(
        LOWER_POLY.into_iter().map(map).collect(),
        with_alpha(Color32::from_rgb(0x4A, 0x9E, 0xC2), alpha),
        Stroke::NONE,
    ));
}

/// Paint a smooth GPU-interpolated radial glow texture with zero concentric banding.
pub fn paint_smooth_glow(
    ctx: &egui::Context,
    painter: &Painter,
    center: Pos2,
    radius: f32,
    alpha: f32,
) {
    let id = Id::new("kanso_smooth_glow_tex");
    let tex = ctx
        .data_mut(|d| d.get_temp::<TextureHandle>(id))
        .unwrap_or_else(|| {
            const SIZE: usize = 256;
            let mut pixels = vec![0u8; SIZE * SIZE * 4];
            let half = (SIZE as f32 - 1.0) * 0.5;
            for y in 0..SIZE {
                for x in 0..SIZE {
                    let dx = (x as f32 - half) / half;
                    let dy = (y as f32 - half) / half;
                    let d2 = dx * dx + dy * dy;
                    let falloff = (1.0 - d2).max(0.0).powi(3);
                    let a = (falloff * 24.0).round().clamp(0.0, 255.0) as u8;
                    let idx = (y * SIZE + x) * 4;
                    pixels[idx] = 0x62;
                    pixels[idx + 1] = 0xD6;
                    pixels[idx + 2] = 0xF5;
                    pixels[idx + 3] = a;
                }
            }
            let img = ColorImage::from_rgba_unmultiplied([SIZE, SIZE], &pixels);
            let handle = ctx.load_texture("kanso_smooth_glow", img, TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
            handle
        });

    let rect = Rect::from_center_size(center, Vec2::splat(radius * 2.0));
    painter.image(
        tex.id(),
        rect,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        with_alpha(Color32::WHITE, alpha),
    );
}

/// Paint a crisp geometric completion badge (pending circle or checked soft-green circle).
pub fn paint_check_badge(ui: &mut egui::Ui, done: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(16.0), egui::Sense::hover());
    let c = rect.center();
    let p = ui.painter();
    if done {
        p.circle_filled(c, 7.0, palette::GREEN_SOFT);
        p.circle_stroke(
            c,
            7.0,
            Stroke::new(1.0_f32, with_alpha(palette::GREEN, 0.55)),
        );
        let pts = [
            Pos2::new(c.x - 3.2, c.y + 0.1),
            Pos2::new(c.x - 0.9, c.y + 2.5),
            Pos2::new(c.x + 3.4, c.y - 2.3),
        ];
        p.line_segment([pts[0], pts[1]], Stroke::new(1.6_f32, palette::GREEN));
        p.line_segment([pts[1], pts[2]], Stroke::new(1.6_f32, palette::GREEN));
    } else {
        p.circle_stroke(c, 6.5, Stroke::new(1.2_f32, palette::TEXT_DIM));
    }
}

fn point_in_convex_poly(x: f32, y: f32, poly: &[(f32, f32)]) -> bool {
    let mut pos = false;
    let mut neg = false;
    let n = poly.len();
    for i in 0..n {
        let (x1, y1) = poly[i];
        let (x2, y2) = poly[(i + 1) % n];
        let cross = (x2 - x1) * (y - y1) - (y2 - y1) * (x - x1);
        if cross > 0.0 {
            pos = true;
        } else if cross < 0.0 {
            neg = true;
        }
        if pos && neg {
            return false;
        }
    }
    true
}

fn rounded_rect_sdf(x: f32, y: f32, half: f32, radius: f32) -> f32 {
    let dx = (x - 0.5).abs() - (half - radius);
    let dy = (y - 0.5).abs() - (half - radius);
    let out = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    out + inside - radius
}

/// Rasterize the 64x64 RGBA Kanso window icon with 2x2 supersampling.
pub fn build_window_icon_rgba() -> Vec<u8> {
    const SIZE: usize = 64;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut sum_r = 0.0f32;
            let mut sum_g = 0.0f32;
            let mut sum_b = 0.0f32;
            let mut sum_a = 0.0f32;
            for sy in 0..2 {
                for sx in 0..2 {
                    let u = (px as f32 + (sx as f32 + 0.5) * 0.5) / SIZE as f32;
                    let v = (py as f32 + (sy as f32 + 0.5) * 0.5) / SIZE as f32;
                    let sdf = rounded_rect_sdf(u, v, 0.46, 0.11);
                    if sdf <= 0.0 {
                        let pad = 0.14;
                        let span = 1.0 - pad * 2.0;
                        let lx = (u - pad) / span;
                        let ly = (v - pad) / span;
                        let (r, g, b) = if point_in_convex_poly(lx, ly, &PILLAR_POLY) {
                            (239.0, 247.0, 252.0)
                        } else if point_in_convex_poly(lx, ly, &UPPER_POLY) {
                            (126.0, 216.0, 244.0)
                        } else if point_in_convex_poly(lx, ly, &LOWER_POLY) {
                            (74.0, 158.0, 194.0)
                        } else if sdf > -0.02 {
                            (44.0, 56.0, 74.0)
                        } else {
                            let mix = v.clamp(0.0, 1.0);
                            (18.0 + mix * 6.0, 25.0 + mix * 7.0, 37.0 + mix * 10.0)
                        };
                        sum_r += r;
                        sum_g += g;
                        sum_b += b;
                        sum_a += 255.0;
                    }
                }
            }
            let idx = (py * SIZE + px) * 4;
            if sum_a > 0.0 {
                rgba[idx] = (sum_r / (sum_a / 255.0)).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (sum_g / (sum_a / 255.0)).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (sum_b / (sum_a / 255.0)).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (sum_a / 4.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    rgba
}

pub fn build_window_icon() -> Option<winit::window::Icon> {
    winit::window::Icon::from_rgba(build_window_icon_rgba(), 64, 64).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_64x64_kanso_window_icon() {
        let rgba = build_window_icon_rgba();
        assert_eq!(rgba.len(), 64 * 64 * 4);
        // Outer corners are transparent (rounded icon).
        assert_eq!(rgba[3], 0);
        // Pillar area is bright and opaque.
        let idx = (32 * 64 + 22) * 4;
        assert_eq!(rgba[idx + 3], 255);
        assert!(rgba[idx] > 200 && rgba[idx + 1] > 220);
        // Also ensure winit accepts the RGBA buffer cleanly.
        assert!(build_window_icon().is_some());
    }

    #[test]
    fn premultiplies_rgba_correctly() {
        let c = rgba(255, 255, 255, 18);
        assert_eq!(c.r(), 18);
        assert_eq!(c.g(), 18);
        assert_eq!(c.b(), 18);
        assert_eq!(c.a(), 18);
    }
}
