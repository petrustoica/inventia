#![forbid(unsafe_code)]
//! The application logo (`assets/inventia-minimal.svg`): rasterised with `resvg`
//! for the window / taskbar icon of every client window, the Home title, and the `.ico` the
//! build script embeds as the `.exe` icon (`assets/inventia.ico`, also used by the installer).

use std::sync::OnceLock;

use resvg::{tiny_skia, usvg};

/// The logo source, compiled in.
pub const LOGO_SVG: &str = include_str!("../../../assets/inventia-minimal.svg");

/// Square sizes stored in `assets/inventia.ico` (Windows picks per DPI / view).
pub const ICO_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

/// Window (title bar) icon size; the taskbar uses [`TASKBAR_ICON_PX`].
pub const WINDOW_ICON_PX: u32 = 32;
pub const TASKBAR_ICON_PX: u32 = 64;

/// Thinnest stroke kept in a raster, in pixels: the logo's hairlines (1.15 of 120 units) would
/// vanish at icon sizes, so small rasters thicken every stroke by the same factor.
pub const MIN_STROKE_PX: f32 = 0.9;

fn parse(svg: &str) -> Option<usvg::Tree> {
    match usvg::Tree::from_str(svg, &usvg::Options::default()) {
        Ok(t) => Some(t),
        Err(e) => {
            log::warn!("logo SVG does not parse: {e}");
            None
        }
    }
}

/// `svg` with every `stroke-width="w"` multiplied by `factor`.
fn scale_strokes(svg: &str, factor: f32) -> String {
    const KEY: &str = "stroke-width=\"";
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(i) = rest.find(KEY) {
        out.push_str(&rest[..i + KEY.len()]);
        rest = &rest[i + KEY.len()..];
        let end = rest.find('"').unwrap_or(rest.len());
        match rest[..end].trim().parse::<f32>() {
            Ok(w) => out.push_str(&format!("{}", w * factor)),
            Err(_) => out.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn min_stroke_width(svg: &str) -> Option<f32> {
    svg.split("stroke-width=\"").skip(1).filter_map(|t| t.split('"').next()?.trim().parse::<f32>().ok()).reduce(f32::min)
}

/// The parsed logo for a `size` px raster (strokes thickened to [`MIN_STROKE_PX`]).
fn tree_for(size: u32) -> Option<std::borrow::Cow<'static, usvg::Tree>> {
    static TREE: OnceLock<Option<usvg::Tree>> = OnceLock::new();
    let base = TREE.get_or_init(|| parse(LOGO_SVG)).as_ref()?;
    let units_per_px = base.size().width().max(base.size().height()) / size.max(1) as f32;
    let factor = min_stroke_width(LOGO_SVG).map_or(1.0, |w| (MIN_STROKE_PX * units_per_px / w).max(1.0));
    if factor <= 1.0 {
        return Some(std::borrow::Cow::Borrowed(base));
    }
    parse(&scale_strokes(LOGO_SVG, factor)).map(std::borrow::Cow::Owned)
}

fn pixmap(size: u32) -> Option<tiny_skia::Pixmap> {
    let tree = tree_for(size)?;
    let tree = tree.as_ref();
    let mut pixmap = tiny_skia::Pixmap::new(size, size)?;
    let s = tree.size();
    // Fit the view box into the square, centred.
    let scale = (size as f32 / s.width()).min(size as f32 / s.height());
    let (dx, dy) = ((size as f32 - s.width() * scale) * 0.5, (size as f32 - s.height() * scale) * 0.5);
    resvg::render(tree, tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, dx, dy), &mut pixmap.as_mut());
    Some(pixmap)
}

/// The logo as straight (non-premultiplied) RGBA, `size` x `size`, row-major.
pub fn rgba(size: u32) -> Option<Vec<u8>> {
    let pm = pixmap(size)?;
    Some(
        pm.pixels()
            .iter()
            .flat_map(|p| {
                let c = p.demultiply();
                [c.red(), c.green(), c.blue(), c.alpha()]
            })
            .collect(),
    )
}

fn icon(size: u32) -> Option<winit::window::Icon> {
    winit::window::Icon::from_rgba(rgba(size)?, size, size).ok()
}

/// Title bar / Alt-Tab icon of every client window.
pub fn window_icon() -> Option<winit::window::Icon> {
    icon(WINDOW_ICON_PX)
}

/// Taskbar icon (Windows uses the large icon there).
pub fn taskbar_icon() -> Option<winit::window::Icon> {
    icon(TASKBAR_ICON_PX)
}

/// A Windows `.ico` with one PNG-compressed entry per [`ICO_SIZES`] size.
pub fn ico_bytes() -> Vec<u8> {
    let pngs: Vec<(u32, Vec<u8>)> =
        ICO_SIZES.iter().filter_map(|&s| pixmap(s).and_then(|p| p.encode_png().ok()).map(|png| (s, png))).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(pngs.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * pngs.len() as u32;
    for (size, png) in &pngs {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        out.extend_from_slice(&[dim, dim, 0, 0]); // width, height, palette, reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in &pngs {
        out.extend_from_slice(png);
    }
    out
}

/// The logo as an egui texture rasterised for `size_pt` points at the current scale (created
/// once per context and pixel size).
pub fn egui_texture(ctx: &egui::Context, size_pt: f32) -> Option<egui::TextureHandle> {
    let px = ((size_pt * ctx.pixels_per_point()).ceil() as u32).clamp(8, 1024);
    let id = egui::Id::new(("inventia_logo_texture", px));
    if let Some(t) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return Some(t);
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([px as usize, px as usize], &rgba(px)?);
    let tex = ctx.load_texture("inventia_logo", image, egui::TextureOptions::LINEAR);
    ctx.data_mut(|d| d.insert_temp(id, tex.clone()));
    Some(tex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_svg_rasterises_at_every_icon_size() {
        for s in ICO_SIZES.iter().copied().chain([WINDOW_ICON_PX, TASKBAR_ICON_PX, 128]) {
            let px = rgba(s).expect("logo rasterises");
            assert_eq!(px.len(), (s * s * 4) as usize);
            let opaque = px.chunks(4).filter(|p| p[3] > 128).count();
            let clear = px.chunks(4).filter(|p| p[3] == 0).count();
            assert!(opaque > 0, "{s} px: the strokes stay visible");
            assert!(clear > 0, "{s} px: the background stays transparent");
        }
        // Light strokes (#E2E8F0) come out light.
        let px = rgba(64).unwrap();
        let p = px.chunks(4).max_by_key(|p| p[3]).unwrap();
        assert!(p[0] > 180 && p[1] > 180 && p[2] > 180, "{p:?}");
        assert!(window_icon().is_some() && taskbar_icon().is_some());
    }

    #[test]
    fn small_rasters_thicken_the_strokes_only() {
        let svg = r#"<path stroke-width="1.5" /><line stroke-width="2" x="stroke-width" />"#;
        assert_eq!(scale_strokes(svg, 2.0), r#"<path stroke-width="3" /><line stroke-width="4" x="stroke-width" />"#);
        assert_eq!(min_stroke_width(LOGO_SVG), Some(1.15));
        // Large rasters keep the drawing as is.
        assert!(matches!(tree_for(256), Some(std::borrow::Cow::Borrowed(_))));
        assert!(matches!(tree_for(16), Some(std::borrow::Cow::Owned(_))));
    }

    #[test]
    fn ico_has_an_entry_per_size_and_matches_the_committed_file() {
        let ico = ico_bytes();
        assert_eq!(&ico[0..4], &[0, 0, 1, 0]);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]) as usize, ICO_SIZES.len());
        for (i, &s) in ICO_SIZES.iter().enumerate() {
            let e = &ico[6 + 16 * i..6 + 16 * (i + 1)];
            assert_eq!(u32::from(e[0]), if s == 256 { 0 } else { s });
            let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
            assert_eq!(&ico[off + 1..off + 4], b"PNG");
        }
        // `assets/inventia.ico` (embedded by build.rs, used by the installer) is this file.
        // Regenerate it with `INVENTIA_WRITE_ICO=1 cargo test -p inventia-client logo`.
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/inventia.ico");
        if std::env::var_os("INVENTIA_WRITE_ICO").is_some() {
            std::fs::write(&path, &ico).expect("write assets/inventia.ico");
        }
        let committed = std::fs::read(&path).expect("assets/inventia.ico exists");
        assert!(committed == ico, "assets/inventia.ico is stale: regenerate it (see comment)");
    }
}
