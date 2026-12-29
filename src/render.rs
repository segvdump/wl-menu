//! tiny-skia rendering for the wl-menu overlay (card, rows, icons, text).

use crate::config::{Config, FontConfig, Theme};
use crate::icons::is_file_or_theme_icon;
use crate::state::{ActionConfirm, MenuSession};
use fontdue::layout::{CoordinateSystem, Layout, LayoutSettings, TextStyle};
use fontdue::{Font, FontSettings};
use std::process::Command;
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Rect, Stroke};

/// Load menu font via fontconfig, same approach as image-picker-wl.
pub fn load_font(font_cfg: &FontConfig) -> Option<Font> {
    let pattern = font_cfg.family.clone();
    let output = Command::new("fc-match")
        .args(["-f", "%{file}", &pattern])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    Font::from_bytes(data, FontSettings::default()).ok()
}

pub struct CardLayout {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub header_height: f32,
    pub row_height: f32,
    pub visible_rows: usize,
}

impl CardLayout {
    pub fn compute(session: &MenuSession, screen_w: u32, screen_h: u32) -> Self {
        let layout = session.config.layout;
        let row_count = session
            .confirm
            .as_ref()
            .map(|_| 2usize)
            .unwrap_or_else(|| session.rows.len().min(layout.max_rows).max(1));
        let header_height = layout.row_height + layout.padding;
        let body_height = row_count as f32 * layout.row_height;
        let height = layout.padding * 2.0 + header_height + body_height;
        let width = layout.width;
        let x = (screen_w as f32 - width) * 0.5;
        let y = screen_h as f32 * 0.18;
        Self {
            x,
            y,
            width,
            height,
            header_height,
            row_height: layout.row_height,
            visible_rows: row_count,
        }
    }
}

/// Render the full-screen menu frame.
pub fn render_frame(
    width: u32,
    height: u32,
    session: &MenuSession,
    font: Option<&Font>,
    layout: &CardLayout,
) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height).expect("pixmap");
    if !session.visible {
        pixmap.fill(Color::TRANSPARENT);
        return pixmap;
    }
    pixmap.fill(session.config.theme.scrim);

    let theme = &session.config.theme;
    let radius = session.config.border_radius();
    draw_round_rect(
        &mut pixmap,
        layout.x,
        layout.y,
        layout.width,
        layout.height,
        radius,
        theme.background,
        Some((theme.border, 1.0)),
    );

    draw_text(
        &mut pixmap,
        font,
        &session.header_title(),
        layout.x + session.config.layout.padding,
        layout.y + session.config.layout.padding,
        session.config.font.size,
        theme.text,
    );

    // Confirm dialog uses the prompt as the title; hide the menu breadcrumb.
    let breadcrumb = session.breadcrumb();
    if session.confirm.is_none() && !breadcrumb.is_empty() && session.filter.is_empty() {
        draw_text(
            &mut pixmap,
            font,
            &breadcrumb,
            layout.x + layout.width - session.config.layout.padding - 120.0,
            layout.y + session.config.layout.padding,
            session.config.font.size * 0.75,
            with_alpha(theme.text, 0.55),
        );
    }

    let rows_top = layout.y + layout.header_height + session.config.layout.padding * 0.5;
    if let Some(confirm) = &session.confirm {
        draw_confirm(
            &mut pixmap,
            font,
            session,
            confirm,
            layout,
            rows_top,
        );
    } else {
        let scroll = session.scroll_offset(layout.visible_rows);
        draw_rows(
            &mut pixmap,
            font,
            session,
            scroll,
            layout,
            rows_top,
            theme,
            session.config.font.size,
        );
    }

    pixmap
}

/// Render the password prompt: the whole text, wrapped, above a masked field.
/// None when it does not fit the screen.
pub fn render_password(
    width: u32,
    height: u32,
    config: &Config,
    font: &Font,
    prompt: &str,
    typed: usize,
) -> Option<Pixmap> {
    // Twice the menu padding: the field has its own border and needs room around it.
    let padding = config.layout.padding * 2.0;
    let size = config.font.size;
    let card_w = config.layout.width.min(width as f32);
    let inner_w = card_w - padding * 2.0;
    let x = (width as f32 - card_w) * 0.5;

    let mut text = Layout::new(CoordinateSystem::PositiveYDown);
    let mut settings = LayoutSettings {
        max_width: Some(inner_w),
        line_height: 1.3,
        ..LayoutSettings::default()
    };
    text.reset(&settings);
    text.append(&[font], &TextStyle::new(prompt, size, 0));
    let base_h = padding * 3.0 + text.height() + config.layout.row_height;
    if inner_w < size || base_h > height as f32 {
        return None;
    }
    // The field grows with the typed text; once the screen is full it shows the last lines.
    let dot = size * 0.4;
    let step = size * 0.75;
    let line_h = size * 1.25;
    let inset = size * 0.75;
    let per_line = (((inner_w - inset * 2.0) / step) as usize).max(1);
    let lines = typed.div_ceil(per_line).max(1);
    let shown = lines.min(1 + ((height as f32 - padding * 2.0 - base_h) / line_h) as usize);
    let extra_h = line_h * (shown - 1) as f32;
    let field_h = config.layout.row_height + extra_h;
    let card_h = base_h + extra_h;
    let y = (height as f32 * 0.18).min((height as f32 - card_h) * 0.5);
    // Lay out again now that the position is known.
    settings.x = x + padding;
    settings.y = y + padding;
    text.reset(&settings);
    text.append(&[font], &TextStyle::new(prompt, size, 0));

    let theme = &config.theme;
    let radius = config.border_radius();
    let border = Some((theme.border, 1.0));
    let mut pixmap = Pixmap::new(width, height)?;
    pixmap.fill(theme.scrim);
    draw_round_rect(&mut pixmap, x, y, card_w, card_h, radius, theme.background, border);
    draw_layout(&mut pixmap, font, &text, theme.text);

    // The accent colour marks the field as the active element.
    let accent = theme.selected_text;
    let field_y = y + card_h - padding - field_h;
    draw_round_rect(
        &mut pixmap,
        x + padding,
        field_y,
        inner_w,
        field_h,
        radius,
        theme.selected_background,
        Some((with_alpha(accent, 0.7), 1.5)),
    );
    let text_x = x + padding + inset;
    let line_y = |line: usize| field_y + config.layout.row_height * 0.5 + line_h * line as f32;
    let on_screen = typed - (lines - shown) * per_line;
    for index in 0..on_screen {
        draw_round_rect(
            &mut pixmap,
            text_x + step * (index % per_line) as f32,
            line_y(index / per_line) - dot * 0.5,
            dot,
            dot,
            dot * 0.5,
            accent,
            None,
        );
    }
    let caret_x = text_x + step * (on_screen - (shown - 1) * per_line) as f32;
    draw_round_rect(
        &mut pixmap,
        caret_x,
        line_y(shown - 1) - size * 0.5,
        2.0,
        size,
        1.0,
        theme.text,
        None,
    );
    Some(pixmap)
}

/// Confirm body: only Yes / Cancel rows (prompt lives in the header).
fn draw_confirm(
    pixmap: &mut Pixmap,
    font: Option<&Font>,
    session: &MenuSession,
    confirm: &ActionConfirm,
    card: &CardLayout,
    rows_top: f32,
) {
    let theme = &session.config.theme;
    let radius = session.config.border_radius();
    let (_, yes, no) = session.confirm_lines();
    let options = [yes.as_str(), no.as_str()];
    for (index, label) in options.iter().enumerate() {
        let y = rows_top + card.row_height * index as f32;
        let selected = confirm.selected == index;
        if selected {
            draw_round_rect(
                pixmap,
                card.x + 8.0,
                y,
                card.width - 16.0,
                card.row_height - 2.0,
                radius,
                theme.selected_background,
                None,
            );
        }
        draw_text(
            pixmap,
            font,
            label,
            card.x + 16.0,
            y + 6.0,
            session.config.font.size,
            if selected {
                theme.selected_text
            } else {
                theme.text
            },
        );
    }
}

fn draw_rows(
    pixmap: &mut Pixmap,
    font: Option<&Font>,
    session: &MenuSession,
    scroll: usize,
    card: &CardLayout,
    rows_top: f32,
    theme: &Theme,
    font_size: f32,
) {
    let rows = &session.rows;
    let selected = session.selected;
    let radius = session.config.border_radius();
    let end = (scroll + card.visible_rows).min(rows.len());
    for (view_i, index) in (scroll..end).enumerate() {
        let Some(row) = rows.get(index) else {
            continue;
        };
        let y = rows_top + view_i as f32 * card.row_height;
        if index == selected {
            draw_round_rect(
                pixmap,
                card.x + 8.0,
                y,
                card.width - 16.0,
                card.row_height - 2.0,
                radius,
                theme.selected_background,
                None,
            );
        }
        let color = if index == selected {
            theme.selected_text
        } else {
            theme.text
        };
        let mut x = card.x + 16.0;
        let icon_size = (card.row_height - 10.0).clamp(16.0, 48.0);
        if !row.icon.is_empty() {
            if let Some(image) = session.icons.get(&row.icon, icon_size.round() as u32) {
                let iy = y + (card.row_height - icon_size) * 0.5;
                blit_icon(pixmap, image.as_ref(), x, iy, icon_size);
                x += icon_size + 8.0;
            } else if !is_file_or_theme_icon(&row.icon) {
                draw_text(pixmap, font, &row.icon, x, y + 6.0, font_size, color);
                x += font_size * 1.4;
            }
        }
        draw_text(pixmap, font, &row.label, x, y + 6.0, font_size, color);
        if !row.detail.is_empty() {
            draw_text(
                pixmap,
                font,
                &row.detail,
                card.x + card.width - 16.0 - row.detail.len() as f32 * font_size * 0.45,
                y + 6.0,
                font_size * 0.75,
                with_alpha(color, 0.65),
            );
        }
    }
}

/// Draw a square app icon, already scaled by the cache.
fn blit_icon(canvas: &mut Pixmap, icon: &Pixmap, x: f32, y: f32, size: f32) {
    if size <= 0.0 {
        return;
    }
    let scale = size / icon.width().max(1) as f32;
    canvas.draw_pixmap(
        0,
        0,
        icon.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, x, y),
        None,
    );
}

/// Map pointer coordinates to a row index inside the card.
pub fn hit_test_row(session: &MenuSession, layout: &CardLayout, x: f32, y: f32) -> Option<usize> {
    if !session.visible {
        return None;
    }
    if x < layout.x || x > layout.x + layout.width || y < layout.y || y > layout.y + layout.height
    {
        return None;
    }
    let rows_top = layout.y + layout.header_height + session.config.layout.padding * 0.5;
    if y < rows_top {
        return None;
    }
    let view_index = ((y - rows_top) / layout.row_height) as usize;
    if session.confirm.is_some() {
        return (view_index < 2).then_some(view_index);
    }
    let scroll = session.scroll_offset(layout.visible_rows);
    let index = scroll + view_index;
    (index < session.rows.len() && view_index < layout.visible_rows).then_some(index)
}

/// Fill (and optional stroke) a rectangle with corner radius.
fn draw_round_rect(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
    fill: Color,
    stroke: Option<(Color, f32)>,
) {
    let path = rounded_rect_path(x, y, width, height, radius);
    let mut paint = Paint::default();
    paint.set_color(fill);
    paint.anti_alias = true;
    pixmap.fill_path(&path, &paint, FillRule::Winding, tiny_skia::Transform::identity(), None);
    if let Some((color, width_px)) = stroke {
        paint.set_color(color);
        let stroke = Stroke {
            width: width_px,
            ..Default::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

/// Build a closed rounded-rect path; radius 0 falls back to a sharp rect.
fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Path {
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    if r < 0.01 {
        let rect = Rect::from_xywh(x, y, w, h).unwrap();
        pb.push_rect(rect);
        return pb.finish().unwrap();
    }
    // Cubic approximation of a quarter circle (kappa).
    let c = r * 0.552_284_75;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + c, y, x + w, y + r - c, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + c, x + w - r + c, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - c, y + h, x, y + h - r + c, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - c, x + r - c, y, x + r, y);
    pb.close();
    pb.finish().unwrap()
}

fn draw_text(
    pixmap: &mut Pixmap,
    font: Option<&Font>,
    text: &str,
    x: f32,
    y: f32,
    size: f32,
    color: Color,
) {
    let Some(font) = font else {
        return;
    };
    let mut layout = Layout::new(CoordinateSystem::PositiveYDown);
    layout.reset(&LayoutSettings {
        x,
        y,
        ..LayoutSettings::default()
    });
    layout.append(&[font], &TextStyle::new(text, size, 0));
    draw_layout(pixmap, font, &layout, color);
}

fn draw_layout(pixmap: &mut Pixmap, font: &Font, layout: &Layout, color: Color) {
    for glyph in layout.glyphs() {
        let (_, bitmap) = font.rasterize_config(glyph.key);
        blit_glyph(
            pixmap,
            &bitmap,
            glyph.width,
            glyph.height,
            glyph.x,
            glyph.y,
            color,
        );
    }
}

fn blit_glyph(
    canvas: &mut Pixmap,
    bitmap: &[u8],
    width: usize,
    height: usize,
    x: f32,
    y: f32,
    color: Color,
) {
    let start_x = x.round() as i32;
    let start_y = y.round() as i32;
    let canvas_w = canvas.width() as usize;
    let canvas_h = canvas.height();
    let pixels = canvas.pixels_mut();
    for row in 0..height {
        for col in 0..width {
            let alpha = bitmap[row * width + col];
            if alpha == 0 {
                continue;
            }
            let px = start_x + col as i32;
            let py = start_y + row as i32;
            if px < 0 || py < 0 {
                continue;
            }
            let px = px as u32;
            let py = py as u32;
            if px >= canvas_w as u32 || py >= canvas_h {
                continue;
            }
            let mut paint = color;
            paint.set_alpha((f32::from(alpha) / 255.0) * color.alpha());
            let src = paint.premultiply().to_color_u8();
            let dst = &mut pixels[canvas_w * py as usize + px as usize];
            blend_pixel_u8(dst, src);
        }
    }
}

fn blend_pixel_u8(dst: &mut tiny_skia::PremultipliedColorU8, src: tiny_skia::PremultipliedColorU8) {
    let sa = f32::from(src.alpha()) / 255.0;
    if sa <= f32::EPSILON {
        return;
    }
    if sa >= 1.0 - f32::EPSILON {
        *dst = src;
        return;
    }
    let inv_sa = 1.0 - sa;
    let da = f32::from(dst.alpha()) / 255.0;
    if let Some(blended) = tiny_skia::PremultipliedColorU8::from_rgba(
        (f32::from(src.red()) + f32::from(dst.red()) * inv_sa)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(src.green()) + f32::from(dst.green()) * inv_sa)
            .round()
            .clamp(0.0, 255.0) as u8,
        (f32::from(src.blue()) + f32::from(dst.blue()) * inv_sa)
            .round()
            .clamp(0.0, 255.0) as u8,
        ((sa + da * inv_sa) * 255.0).round().clamp(0.0, 255.0) as u8,
    ) {
        *dst = blended;
    }
}

fn with_alpha(color: Color, alpha: f32) -> Color {
    let mut out = color;
    out.set_alpha(alpha);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First and last row that differ from the scrim, checking the card's side margins.
    fn card_rows(frame: &Pixmap, config: &Config) -> (usize, usize) {
        let width = frame.width() as usize;
        let card_x = (width - config.layout.width as usize) / 2;
        let scrim = frame.pixels()[0];
        let mut rows = Vec::new();
        for (y, row) in frame.pixels().chunks(width).enumerate() {
            // Nothing may be drawn outside the card (1px for the border).
            assert!(row[..card_x - 1].iter().all(|pixel| *pixel == scrim), "row {y}");
            assert!(row[width - card_x + 1..].iter().all(|pixel| *pixel == scrim), "row {y}");
            if row[width / 2] != scrim {
                rows.push(y);
            }
        }
        (rows[0], rows[rows.len() - 1])
    }

    #[test]
    fn password_card_grows_with_the_prompt() {
        let config = Config::default();
        let font = load_font(&config.font).expect("a font from fontconfig");
        let render = |prompt: &str, height| {
            render_password(1000, height, &config, &font, prompt, 3)
        };
        let card_height = |prompt: &str| {
            let (top, bottom) = card_rows(&render(prompt, 800).unwrap(), &config);
            bottom - top
        };

        let one = card_height("Fake prompt:");
        assert!(card_height("Fake\nprompt\non four\nlines:") > one);
        assert!(card_height(&"fake words ".repeat(30)) > one);
        // A single token longer than the card, like a path or a fingerprint.
        assert!(card_height(&"x".repeat(200)) > one);

        // Never show a cut prompt.
        assert!(render(&"line\n".repeat(200), 800).is_none());
        assert!(render("Fake prompt:", 20).is_none());
    }

    #[test]
    fn password_field_shows_the_count_only() {
        let config = Config::default();
        let font = load_font(&config.font).expect("a font from fontconfig");
        let render = |typed| render_password(1000, 800, &config, &font, "Fake:", typed).unwrap();
        let bottom = |typed| card_rows(&render(typed), &config).1;
        assert!(bottom(100) > bottom(1), "the field grows with long input");
        // Every key is visible, across line changes and up to the longest input.
        let narrow = |typed| render_password(430, 300, &config, &font, "Fake:", typed).unwrap();
        for typed in (1..=80).chain(1000..=1023) {
            assert!(narrow(typed) != narrow(typed - 1), "{typed}");
        }
        assert!(bottom(1023) < 799);
        // On a screen that fits one line only, the last line is shown.
        let small = |typed| render_password(1000, 130, &config, &font, "Fake:", typed).unwrap();
        assert!(small(1000) != small(1001));
    }
}
