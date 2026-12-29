//! Screen and window capture, shared by every non-macOS backend.
//!
//! `xcap` already abstracts Windows' DXGI/GDI path and Linux's X11 path, so the
//! only platform-aware part left is which window belongs to which pid.
//!
//! On Linux hybrid sessions (Wayland + X11), we never mutate `WAYLAND_DISPLAY`:
//! that is UB with concurrent threads. Window enumeration already goes through
//! X11/`xcb` when `DISPLAY` is set. Display capture uses `xcap` only; list and
//! capture stay consistent (no grim-only displays advertised without capture).

use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::{ImageEncoder, RgbaImage, imageops::FilterType};
use xcap::{Monitor, Window};

use crate::platform::{DesktopError, Result};

/// Run a capture call that may panic inside `xcap`.
///
/// `xcap` panics rather than erroring on unsupported compositors and protocol
/// versions. Those are ordinary conditions for us — a headless box, an old
/// Wayland — so they become tool errors instead of killing the process.
fn guarded<T>(what: &str, call: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)) {
        Ok(result) => result,
        Err(_) => Err(DesktopError::new(format!(
            "{what} is not supported by this display server — the Wayland screenshot protocols \
             vary by compositor. Use get_app_state to read the UI instead; it does not need a \
             screen capture"
        ))),
    }
}

/// Matches the macOS server's default, which keeps a full-screen capture around
/// 200-400 KB of base64 — large enough to read UI text, small enough to not
/// dominate a model's context window.
pub const DEFAULT_MAX_WIDTH: u32 = 1400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureFormat {
    Png,
    /// JPEG at this quality (1-100).
    Jpeg(u8),
}

/// JPEG quality when the caller does not ask for one: small enough for a live
/// stream, still legible for text.
pub const DEFAULT_JPEG_QUALITY: u8 = 55;

impl CaptureFormat {
    pub fn parse(value: Option<&str>, quality: Option<i64>) -> Result<Self> {
        match value.unwrap_or("png").to_ascii_lowercase().as_str() {
            "png" => Ok(Self::Png),
            "jpeg" | "jpg" => Ok(Self::Jpeg(
                quality.map_or(DEFAULT_JPEG_QUALITY, |quality| quality.clamp(1, 100) as u8),
            )),
            other => Err(DesktopError::new(format!(
                "unsupported screenshot format '{other}' — use png or jpeg"
            ))),
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg(_) => "image/jpeg",
        }
    }
}

/// The size `width`×`height` becomes when scaled to `max_width`, keeping its
/// aspect; unchanged when it already fits or `max_width` is 0.
fn scaled_size(width: u32, height: u32, max_width: u32) -> Option<(u32, u32)> {
    (max_width > 0 && width > max_width).then(|| {
        let scaled = ((height as f64) * (max_width as f64) / (width as f64)).round().max(1.0) as u32;
        (max_width, scaled)
    })
}

/// Scale a capture down to `max_width`, keeping its aspect.
///
/// Bilinear, like the `image` crate's Triangle filter it replaces, but with
/// SIMD convolution (AVX2/SSE4.1/NEON, picked at run time): a 2560-wide
/// capture to 1400 went from ~57 ms to ~13 ms, and resizing was most of a
/// screenshot's encode time. Channels are filtered independently, as before.
pub(crate) fn downscale(image: RgbaImage, max_width: u32) -> RgbaImage {
    let Some((width, height)) = scaled_size(image.width(), image.height(), max_width) else {
        return image;
    };
    resize_rgba(&image, width, height)
        .unwrap_or_else(|| image::imageops::resize(&image, width, height, FilterType::Triangle))
}

/// Resize RGBA pixels with `fast_image_resize`; None if it refuses the sizes.
pub(crate) fn resize_rgba(image: &RgbaImage, width: u32, height: u32) -> Option<RgbaImage> {
    use fast_image_resize as fr;
    let source = fr::images::ImageRef::new(image.width(), image.height(), image.as_raw(), fr::PixelType::U8x4).ok()?;
    let mut target = fr::images::Image::new(width, height, fr::PixelType::U8x4);
    let options = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Bilinear));
    fr::Resizer::new().resize(&source, &mut target, &options).ok()?;
    RgbaImage::from_raw(width, height, target.into_vec())
}

fn encode_image(image: RgbaImage, format: CaptureFormat) -> Result<Vec<u8>> {
    let (width, height) = image.dimensions();
    let mut buffer = Vec::new();
    match format {
        CaptureFormat::Png => {
            // RGBA as captured: dropping alpha first made PNGs ~10% smaller but
            // cost more in conversion (fresh pages on Windows) than it saved.
            PngEncoder::new_with_quality(&mut buffer, CompressionType::Fast, PngFilter::Adaptive)
                .write_image(image.as_raw(), width, height, image::ExtendedColorType::Rgba8)
                .map_err(|error| DesktopError::new(format!("failed to encode PNG: {error}")))?;
        }
        CaptureFormat::Jpeg(quality) => {
            // `jpeg-encoder` with its AVX2 path (picked at run time): about a
            // third of the `image` crate's encoder time, and it reads RGBA
            // as is. JPEG has no alpha channel, so alpha is dropped.
            let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
                return Err(DesktopError::new(format!(
                    "a {width}×{height} capture is too large for JPEG — pass a smaller max_width"
                )));
            };
            jpeg_encoder::Encoder::new(&mut buffer, quality.clamp(1, 100))
                .encode(image.as_raw(), w, h, jpeg_encoder::ColorType::Rgba)
                .map_err(|error| DesktopError::new(format!("failed to encode JPEG: {error}")))?;
        }
    }
    Ok(buffer)
}

/// Whether the session is Wayland, matching how `xcap` decides.
pub(crate) fn on_wayland() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var("XDG_SESSION_TYPE").is_ok_and(|value| value == "wayland")
            || std::env::var("WAYLAND_DISPLAY").is_ok_and(|value| !value.is_empty()))
}

pub fn list_displays() -> Result<String> {
    guarded("display enumeration", list_displays_inner)
}

fn list_displays_inner() -> Result<String> {
    let monitors = Monitor::all()
        .map_err(|error| DesktopError::new(format!("failed to enumerate displays: {error}")))?;
    if monitors.is_empty() {
        return Ok("no displays detected".to_string());
    }

    let mut lines = Vec::new();
    for (index, (monitor, frame)) in monitors.iter().zip(display_frames(&monitors)).enumerate() {
        let name = monitor.name().unwrap_or_else(|_| format!("display {index}"));
        let primary = monitor.is_primary().unwrap_or(false);
        lines.push(format!(
            "[{index}] {name}  {:.0}x{:.0}  at ({:.0},{:.0}){}",
            frame.width,
            frame.height,
            frame.x,
            frame.y,
            if primary { "  PRIMARY" } else { "" }
        ));
    }
    Ok(lines.join("\n"))
}

/// Where each display sits, in the coordinates click/hover/drag take.
///
/// On Linux those are X screen pixels, because input goes through XTEST. xcap
/// divides its monitor geometry by a scale factor (Xft.dpi / 96 on X11, the
/// physical-to-logical ratio on Wayland), and GNOME runs Xwayland at a
/// different size again, so read the RandR monitors ourselves (#41).
fn display_frames(monitors: &[Monitor]) -> Vec<CaptureFrame> {
    #[cfg(target_os = "linux")]
    let randr = randr_monitors();
    monitors
        .iter()
        .map(|monitor| {
            #[cfg(target_os = "linux")]
            if let Some(frame) = monitor.id().ok().and_then(|output| randr_frame(&randr, output)) {
                return frame;
            }
            CaptureFrame {
                x: f64::from(monitor.x().unwrap_or(0)),
                y: f64::from(monitor.y().unwrap_or(0)),
                width: f64::from(monitor.width().unwrap_or(0)),
                height: f64::from(monitor.height().unwrap_or(0)),
            }
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn randr_monitors() -> Vec<x11rb::protocol::randr::MonitorInfo> {
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::ConnectionExt as _;

    let Ok((connection, screen)) = x11rb::connect(None) else {
        return Vec::new();
    };
    let Some(root) = connection.setup().roots.get(screen).map(|screen| screen.root) else {
        return Vec::new();
    };
    connection
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.monitors)
        .unwrap_or_default()
}

/// The RandR monitor that drives `output`, which is what xcap's `Monitor::id`
/// returns on Linux.
#[cfg(target_os = "linux")]
fn randr_frame(monitors: &[x11rb::protocol::randr::MonitorInfo], output: u32) -> Option<CaptureFrame> {
    let monitor = monitors.iter().find(|monitor| monitor.outputs.contains(&output))?;
    Some(CaptureFrame {
        x: f64::from(monitor.x),
        y: f64::from(monitor.y),
        width: f64::from(monitor.width),
        height: f64::from(monitor.height),
    })
}

/// Where a capture sits on screen, so the tool text can tell the model how an
/// image pixel maps back to the coordinates click/hover/zoom take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone)]
pub struct Capture {
    pub bytes: Vec<u8>,
    pub frame: CaptureFrame,
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// The one colour every pixel has, when the capture is a single flat fill.
    pub solid: Option<[u8; 3]>,
}

/// The text every screenshot/zoom result carries: the mapping line, after a
/// warning when the capture has nothing in it.
pub fn caption(capture: &Capture, label: &str) -> String {
    let mapping = mapping_text(capture, label);
    match solid_note(capture) {
        Some(note) => format!("{note}

{mapping}"),
        None => mapping,
    }
}

/// A window or display that really is one flat colour is rare; a capture the
/// OS withheld (a sandboxed process, another desktop, a locked screen, a
/// window protected from capture) comes back exactly like this, without an
/// error, and looks to the model like an app that failed to draw.
fn solid_note(capture: &Capture) -> Option<String> {
    let [r, g, b] = capture.solid?;
    let colour = if [r, g, b] == [0, 0, 0] {
        "entirely black".to_string()
    } else {
        format!("a single flat colour (#{r:02x}{g:02x}{b:02x})")
    };
    let why = crate::platform::desktop_access_warning().unwrap_or_else(|| {
        "the window may be protected from capture (DRM video, some password managers) or not drawn yet,          or the screen may be locked or asleep. Use get_app_state to read it instead"
            .to_string()
    });
    Some(format!("warning: this capture is {colour}, which usually means the pixels were withheld, not drawn: {why}"))
}

fn solid_colour(image: &RgbaImage) -> Option<[u8; 3]> {
    let mut pixels = image.pixels();
    let first = pixels.next()?;
    let colour = [first[0], first[1], first[2]];
    pixels.all(|pixel| pixel.0[..3] == colour).then_some(colour)
}

/// The mapping line every screenshot/zoom result carries. Screen coordinates on
/// Windows and X11 are the physical pixels `xcap` captures (on Windows because
/// the process is per-monitor DPI aware, see `use_physical_pixels`), so a
/// full-size capture maps 1:1 and only downscaling changes the ratio. A scaled
/// Wayland session is the exception: its Xwayland screen, which XTEST clicks
/// in, need not match the compositor's physical pixels (see `display_frames`).
pub fn mapping_text(capture: &Capture, label: &str) -> String {
    let sx = f64::from(capture.pixel_width) / capture.frame.width.max(1.0);
    let sy = f64::from(capture.pixel_height) / capture.frame.height.max(1.0);
    let ox = capture.frame.x.round();
    let oy = capture.frame.y.round();
    format!(
        "{label}: screen origin ({ox:.0}, {oy:.0}), size {:.0}×{:.0}; image {}×{} px ({sx:.3} px per screen unit). \
         To act on something seen at image pixel (px, py): x = {ox:.0} + px / {sx:.3}, y = {oy:.0} + py / {sy:.3}. \
         Prefer element ids from get_app_state when the target is listed there; use zoom on a region to read small text.",
        capture.frame.width, capture.frame.height, capture.pixel_width, capture.pixel_height
    )
}

pub(crate) fn finish(image: RgbaImage, frame: CaptureFrame, max_width: u32, format: CaptureFormat) -> Result<Capture> {
    let image = downscale(image, max_width);
    let (pixel_width, pixel_height) = (image.width(), image.height());
    let solid = solid_colour(&image);
    Ok(Capture { bytes: encode_image(image, format)?, frame, pixel_width, pixel_height, solid })
}

pub fn capture_display(index: usize, max_width: u32, format: CaptureFormat) -> Result<Capture> {
    guarded("display capture", || capture_display_inner(index, max_width, format))
}

fn capture_display_inner(index: usize, max_width: u32, format: CaptureFormat) -> Result<Capture> {
    let monitors = Monitor::all()
        .map_err(|error| DesktopError::new(format!("failed to enumerate displays: {error}")))?;
    let monitor = monitors.get(index).ok_or_else(|| {
        DesktopError::new(format!(
            "display {index} does not exist — call list_displays ({} attached)",
            monitors.len()
        ))
    })?;
    let frame = display_frames(&monitors)[index];
    let image = monitor
        .capture_image()
        .map_err(|error| DesktopError::new(format!("failed to capture display: {error}")))?;
    finish(image, frame, max_width, format)
}

/// Capture one region of the screen at full resolution. The region is given in
/// screen coordinates; it is clipped to the display that contains its centre.
pub fn capture_region(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    max_width: u32,
    format: CaptureFormat,
) -> Result<Capture> {
    guarded("region capture", || capture_region_inner(x0, y0, x1, y1, max_width, format))
}

fn capture_region_inner(
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
    max_width: u32,
    format: CaptureFormat,
) -> Result<Capture> {
    let (left, right) = (x0.min(x1), x0.max(x1));
    let (top, bottom) = (y0.min(y1), y0.max(y1));
    if right - left < 4.0 || bottom - top < 4.0 {
        return Err(DesktopError::new("zoom region must be at least 4×4"));
    }
    let monitors = Monitor::all()
        .map_err(|error| DesktopError::new(format!("failed to enumerate displays: {error}")))?;
    let (cx, cy) = ((left + right) / 2.0, (top + bottom) / 2.0);
    let frames = display_frames(&monitors);
    let (monitor, display) = monitors
        .iter()
        .zip(frames.iter().copied())
        .find(|(_, d)| cx >= d.x && cx < d.x + d.width && cy >= d.y && cy < d.y + d.height)
        .or_else(|| monitors.first().zip(frames.first().copied()))
        .ok_or_else(|| DesktopError::new("no display contains that region — call list_displays"))?;
    let (mx, my) = (display.x, display.y);
    let image = monitor
        .capture_image()
        .map_err(|error| DesktopError::new(format!("failed to capture display: {error}")))?;
    // The capture is in physical pixels; screen coordinates may not be (a
    // scaled Xwayland screen, say), so derive the ratio from the image itself.
    let ratio_x = f64::from(image.width()) / if display.width > 0.0 { display.width } else { f64::from(image.width()) };
    let ratio_y = f64::from(image.height()) / if display.height > 0.0 { display.height } else { f64::from(image.height()) };
    let px0 = (((left - mx) * ratio_x).floor().max(0.0) as u32).min(image.width().saturating_sub(1));
    let py0 = (((top - my) * ratio_y).floor().max(0.0) as u32).min(image.height().saturating_sub(1));
    let px1 = (((right - mx) * ratio_x).ceil().max(0.0) as u32).min(image.width());
    let py1 = (((bottom - my) * ratio_y).ceil().max(0.0) as u32).min(image.height());
    if px1 <= px0 + 1 || py1 <= py0 + 1 {
        return Err(DesktopError::new("zoom region lies outside the display"));
    }
    let cropped = image::imageops::crop_imm(&image, px0, py0, px1 - px0, py1 - py0).to_image();
    let frame = CaptureFrame {
        x: mx + f64::from(px0) / ratio_x,
        y: my + f64::from(py0) / ratio_y,
        width: f64::from(px1 - px0) / ratio_x,
        height: f64::from(py1 - py0) / ratio_y,
    };
    finish(cropped, frame, max_width, format)
}

/// Capture the largest window owned by `pid`.
///
/// Largest rather than frontmost: a foreground app often also owns tooltips and
/// tiny helper windows, and the biggest one is reliably the document window the
/// model means. Returns the window title alongside the PNG so the tool text can
/// name what it captured.
pub fn capture_app_window(pid: u32, max_width: u32, format: CaptureFormat) -> Result<(Capture, String)> {
    guarded("window capture", || capture_app_window_inner(pid, max_width, format))
}

fn capture_app_window_inner(pid: u32, max_width: u32, format: CaptureFormat) -> Result<(Capture, String)> {
    let windows = Window::all()
        .map_err(|error| DesktopError::new(format!("failed to enumerate windows: {error}")))?;
    let window = pick_window(&windows, pid, None)?;
    let title = window.title().unwrap_or_default();
    let (image, frame) = window_pixels(window)?;
    Ok((finish(image, frame, max_width, format)?, title))
}

/// The raw pixels of one of `pid`'s windows and where it sits on screen, for
/// OCR. The largest window, unless `window` names one by its native id.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn capture_window_image(pid: u32, window: Option<u32>) -> Result<(RgbaImage, CaptureFrame)> {
    guarded("window capture", || {
        let windows = Window::all()
            .map_err(|error| DesktopError::new(format!("failed to enumerate windows: {error}")))?;
        window_pixels(pick_window(&windows, pid, window)?)
    })
}

fn pick_window(windows: &[Window], pid: u32, wanted: Option<u32>) -> Result<&Window> {
    let mut best: Option<(u32, &Window)> = None;
    for window in windows {
        if window.pid().unwrap_or(0) != pid || window.is_minimized().unwrap_or(false) {
            continue;
        }
        if wanted.is_some() && window.id().ok() != wanted {
            continue;
        }
        let area = window.width().unwrap_or(0).saturating_mul(window.height().unwrap_or(0));
        if area == 0 {
            continue;
        }
        if best.as_ref().is_none_or(|(best_area, _)| area > *best_area) {
            best = Some((area, window));
        }
    }

    best.map(|(_, window)| window).ok_or_else(|| {
        DesktopError::new(format!(
            "pid {pid} has no capturable window — it may be minimized or have no UI"
        ))
    })
}

fn window_pixels(window: &Window) -> Result<(RgbaImage, CaptureFrame)> {
    let frame = CaptureFrame {
        x: f64::from(window.x().unwrap_or(0)),
        y: f64::from(window.y().unwrap_or(0)),
        width: f64::from(window.width().unwrap_or(0)),
        height: f64::from(window.height().unwrap_or(0)),
    };
    let image = window_image(window)?.map_err(|error| DesktopError::new(format!("failed to capture window: {error}")))?;
    Ok((image, frame))
}

#[cfg(not(windows))]
fn window_image(window: &Window) -> Result<xcap::XCapResult<RgbaImage>> {
    Ok(window.capture_image())
}

/// The window draws itself for a capture, so one that is frozen would hold up
/// the server for as long as it is.
#[cfg(windows)]
fn window_image(window: &Window) -> Result<xcap::XCapResult<RgbaImage>> {
    use crate::platform::windows::{in_time, is_hung};
    let id = window.id().unwrap_or(0);
    let drawing = window.clone();
    let image = if is_hung(id) { None } else { in_time(std::time::Duration::from_secs(4), || is_hung(id), move || drawing.capture_image()) };
    image.ok_or_else(|| {
        DesktopError::new(format!(
            "the window {} — it is frozen, or too busy to draw itself, so it cannot be captured. Wait and try again, or \
             capture the whole display to see it",
            crate::platform::NOT_RESPONDING
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_MAX_WIDTH, CaptureFormat, encode_image};
    use image::RgbaImage;

    #[test]
    fn encodes_a_png_signature() {
        let png = encode_image(RgbaImage::new(4, 4), CaptureFormat::Png)
            .expect("encodes");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn encodes_a_jpeg_signature() {
        let jpeg = encode_image(RgbaImage::new(8, 8), CaptureFormat::Jpeg(55))
            .expect("encodes");
        assert_eq!(&jpeg[..2], b"\xff\xd8");
    }

    #[test]
    fn downscales_only_when_wider_than_the_limit() {
        // Narrower than the cap: dimensions must survive untouched, since
        // upscaling would waste tokens without adding detail.
        let small = super::finish(RgbaImage::new(100, 50), frame(), 400, CaptureFormat::Png).expect("encodes").bytes;
        let decoded = image::load_from_memory(&small).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (100, 50));

        // Wider than the cap: scaled down, aspect ratio preserved.
        let large = super::finish(RgbaImage::new(1000, 500), frame(), 400, CaptureFormat::Png).expect("encodes").bytes;
        let decoded = image::load_from_memory(&large).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (400, 200));
    }

    #[test]
    fn mapping_text_states_origin_and_scale() {
        let capture = super::Capture {
            bytes: Vec::new(),
            frame: super::CaptureFrame { x: 100.0, y: 50.0, width: 800.0, height: 600.0 },
            pixel_width: 400,
            pixel_height: 300,
            solid: None,
        };
        let text = super::mapping_text(&capture, "window");
        assert!(text.contains("screen origin (100, 50)"), "{text}");
        assert!(text.contains("0.500 px per screen unit"), "{text}");
        assert!(text.contains("x = 100 + px / 0.500"), "{text}");
    }

    #[test]
    fn a_flat_capture_is_flagged_and_a_drawn_one_is_not() {
        let black = super::finish(RgbaImage::new(40, 30), frame(), 0, CaptureFormat::Png).expect("captures");
        assert_eq!(black.solid, Some([0, 0, 0]));
        let text = super::caption(&black, "window");
        assert!(text.starts_with("warning: this capture is entirely black"), "{text}");
        assert!(text.contains("screen origin (0, 0)"), "{text}");

        let mut drawn = RgbaImage::new(40, 30);
        drawn.put_pixel(7, 9, image::Rgba([255, 255, 255, 255]));
        let drawn = super::finish(drawn, frame(), 0, CaptureFormat::Png).expect("captures");
        assert_eq!(drawn.solid, None);
        assert!(!super::caption(&drawn, "window").contains("warning"));
    }

    fn frame() -> super::CaptureFrame {
        super::CaptureFrame { x: 0.0, y: 0.0, width: 40.0, height: 30.0 }
    }

    /// A deterministic stand-in for a desktop capture: flat panels, rows of
    /// glyph-sized marks with anti-aliased edges, and one photo-like block.
    pub(super) fn synthetic_screen(width: u32, height: u32) -> RgbaImage {
        let mut seed: u32 = 0x9e37_79b9;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut image = RgbaImage::from_pixel(width, height, image::Rgba([250, 250, 252, 255]));
        // Sidebar, toolbar and a card.
        for (x0, y0, x1, y1, shade) in [(0, 0, width / 6, height, 236u8), (0, 0, width, 64, 228), (width / 3, height / 5, width - 80, height / 2, 244)] {
            for y in y0..y1.min(height) {
                for x in x0..x1.min(width) {
                    image.put_pixel(x, y, image::Rgba([shade, shade, shade.saturating_add(4), 255]));
                }
            }
        }
        // Lines of text: marks 4-9 px wide, 11 px tall, edges half-tone.
        let mut y = 90;
        while y + 14 < height {
            let mut x = width / 6 + 24 + next() % 40;
            let end = width - 60 - next() % (width / 3);
            while x + 10 < end {
                let w = 4 + next() % 6;
                for dy in 0..11 {
                    for dx in 0..w {
                        let edge = dx == 0 || dx == w - 1 || dy == 0 || dy == 10;
                        let ink = if edge { 150 } else { 32 + (next() % 24) as u8 };
                        image.put_pixel(x + dx, y + dy, image::Rgba([ink, ink, ink.saturating_add(10), 255]));
                    }
                }
                x += w + 1 + if next() % 7 == 0 { 6 } else { 0 };
            }
            y += 22 + if next() % 9 == 0 { 18 } else { 0 };
        }
        // A photo: smooth gradient with sensor noise.
        let (px, py, pw, ph) = (width / 2, height * 3 / 5, width / 3, height / 3);
        for y in py..(py + ph).min(height) {
            for x in px..(px + pw).min(width) {
                let noise = (next() % 9) as u8;
                let r = ((x - px) * 200 / pw) as u8 + noise;
                let g = ((y - py) * 180 / ph) as u8 + noise;
                image.put_pixel(x, y, image::Rgba([r, g, 120 + noise, 255]));
            }
        }
        image
    }

    /// Capture encode cost, by stage. Not run by default:
    ///   cargo test --release -- --ignored --nocapture encode_benchmark
    #[test]
    #[ignore]
    fn encode_benchmark() {
        use base64::Engine as _;
        use std::time::Instant;
        let frame = super::CaptureFrame { x: 0.0, y: 0.0, width: 2560.0, height: 1600.0 };
        let screen = synthetic_screen(2560, 1600);
        let runs = 15;
        let time = |label: &str, run: &dyn Fn() -> usize| {
            run();
            let mut samples = Vec::with_capacity(runs);
            let mut bytes = 0;
            for _ in 0..runs {
                let start = Instant::now();
                bytes = run();
                samples.push(start.elapsed().as_secs_f64() * 1000.0);
            }
            samples.sort_by(f64::total_cmp);
            println!("BENCH {label:<34} median {:>8.2} ms  min {:>8.2} ms  {bytes:>9} bytes", samples[runs / 2], samples[0]);
        };
        time("screenshot png 2560->1400", &|| super::finish(screen.clone(), frame, DEFAULT_MAX_WIDTH, CaptureFormat::Png).unwrap().bytes.len());
        time("screenshot jpeg55 2560->1400", &|| super::finish(screen.clone(), frame, DEFAULT_MAX_WIDTH, CaptureFormat::Jpeg(55)).unwrap().bytes.len());
        time("zoom png full res 640x400", &|| {
            let region = image::imageops::crop_imm(&screen, 600, 300, 640, 400).to_image();
            super::finish(region, frame, DEFAULT_MAX_WIDTH, CaptureFormat::Png).unwrap().bytes.len()
        });
        time("display png full res 2560", &|| super::finish(screen.clone(), frame, 0, CaptureFormat::Png).unwrap().bytes.len());
        let png = super::finish(screen.clone(), frame, DEFAULT_MAX_WIDTH, CaptureFormat::Png).unwrap().bytes;
        time("base64 of the 1400 png", &|| base64::engine::general_purpose::STANDARD.encode(&png).len());
        time("clone only (baseline cost)", &|| screen.clone().len());
    }

    #[test]
    fn a_zero_max_width_disables_downscaling() {
        let png = super::finish(RgbaImage::new(80, 20), frame(), 0, CaptureFormat::Png).expect("encodes").bytes;
        let decoded = image::load_from_memory(&png).expect("decodes");
        assert_eq!((decoded.width(), decoded.height()), (80, 20));
    }

    /// #41: GNOME at 150% runs Xwayland at 5120x2880 for a 3840x2160 panel;
    /// the frame must be the X screen XTEST clicks in, not xcap's 3413x1920.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_display_frame_is_the_randr_monitor_driving_its_output() {
        use x11rb::protocol::randr::MonitorInfo;
        let monitor = |x, width, outputs: Vec<u32>| MonitorInfo {
            name: 0,
            primary: false,
            automatic: true,
            x,
            y: 0,
            width,
            height: 2880,
            width_in_millimeters: 0,
            height_in_millimeters: 0,
            outputs,
        };
        let monitors = [monitor(0, 5120, vec![71]), monitor(5120, 2560, vec![72, 73])];
        let frame = super::randr_frame(&monitors, 73).expect("found");
        assert_eq!(frame, super::CaptureFrame { x: 5120.0, y: 0.0, width: 2560.0, height: 2880.0 });
        assert_eq!(super::randr_frame(&monitors, 71).map(|frame| frame.width), Some(5120.0));
        assert_eq!(super::randr_frame(&monitors, 99), None);

        let capture = super::Capture {
            bytes: Vec::new(),
            frame: super::randr_frame(&monitors, 71).expect("found"),
            pixel_width: 3840,
            pixel_height: 2160,
            solid: None,
        };
        assert!(super::mapping_text(&capture, "display 0").contains("0.750 px per screen unit"));
    }
}
