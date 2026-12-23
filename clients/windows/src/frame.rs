//! Captured pixels to the frame that is sent, pure: D3D11 readback rows to a
//! packed BGRA image, the full-screen crop, the Private-mode composite (only
//! the target's own window captures on black, nothing else), downscaling,
//! and the 24-bit BGR rows the JPEG encoder takes.

/// Packed 8-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bgra {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Limit the longer edge before encoding. A second resize by the model
/// can put its pixel coordinates in a different space than the sent frame.
pub const MAX_EDGE: u32 = 1920;

/// Width limit for callers of the original width-only scaler.
pub const MAX_WIDTH: u32 = MAX_EDGE;

/// Target `(width, height)` produced by [`fit`] for an image of `(width, height)`
/// under `max_edge`, preserving aspect ratio. Returns `(width, height)` unchanged
/// when already within `max_edge`.
pub fn fitted_size(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let edge = max_edge.max(1);
    if width == 0 || height == 0 || (width <= edge && height <= edge) {
        return (width, height);
    }
    if height <= width {
        let w = edge;
        let h = ((height as u64 * w as u64) / width as u64).max(1) as u32;
        (w, h)
    } else {
        let h = edge;
        let w = ((width as u64 * h as u64) / height as u64).max(1) as u32;
        (w, h)
    }
}

/// Scale down until neither edge is over `max_edge` (box filter, aspect kept).
pub fn fit(src: Bgra, max_edge: u32) -> Bgra {
    let edge = max_edge.max(1);
    if src.height <= src.width.max(edge) || src.width == 0 {
        return downscale(src, edge);
    }
    // Fix the height directly. A narrow crop may already be one pixel wide.
    let width = ((src.width as u64 * edge as u64) / src.height as u64).max(1) as u32;
    resize(src, width, edge)
}

/// Whether a captured frame's content size has pixels to read. Windows
/// Graphics Capture sends 0x0 (or negative) sizes while a window is
/// minimized or being resized; such a frame is skipped.
pub fn has_pixels(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

impl Bgra {
    pub fn black(width: u32, height: u32) -> Bgra {
        let mut data = vec![0u8; width as usize * height as usize * 4];
        for px in data.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Bgra { width, height, data }
    }

    /// Rows of a mapped staging texture (`row_pitch` bytes apart, padded).
    pub fn from_rows(width: u32, height: u32, row_pitch: usize, src: &[u8]) -> Result<Bgra, String> {
        let row = width as usize * 4;
        if row_pitch < row || src.len() < row_pitch * (height as usize).saturating_sub(1) + row {
            return Err("capture: short texture readback".into());
        }
        let mut data = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            data.extend_from_slice(&src[y * row_pitch..y * row_pitch + row]);
        }
        Ok(Bgra { width, height, data })
    }

    fn px(&self, x: u32, y: u32) -> &[u8] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        &self.data[i..i + 4]
    }
}

fn clamp_rect(r: [f64; 4], w: u32, h: u32) -> Option<[u32; 4]> {
    let x0 = r[0].floor().max(0.0) as i64;
    let y0 = r[1].floor().max(0.0) as i64;
    let x1 = ((r[0] + r[2]).ceil() as i64).min(w as i64);
    let y1 = ((r[1] + r[3]).ceil() as i64).min(h as i64);
    (x1 > x0 && y1 > y0).then_some([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
}

/// The part of `src` (whose top-left pixel is at global `origin`) inside
/// `region` (global pixels).
pub fn crop(src: &Bgra, origin: [f64; 2], region: [f64; 4]) -> Result<Bgra, String> {
    let local = [region[0] - origin[0], region[1] - origin[1], region[2], region[3]];
    let [x, y, w, h] = clamp_rect(local, src.width, src.height).ok_or("capture: region outside the display")?;
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * src.width as usize + x as usize) * 4;
        data.extend_from_slice(&src.data[start..start + w as usize * 4]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

/// Crop `src` (which covers `monitor_size` global pixels starting at `origin`,
/// either at native resolution or already GPU-downscaled) to `region`.
/// When `region` covers the entire monitor, avoids redundant pixel-by-pixel cropping.
pub fn crop_scaled(src: &Bgra, origin: [f64; 2], monitor_size: [u32; 2], region: [f64; 4]) -> Result<Bgra, String> {
    let mon_w = monitor_size[0] as f64;
    let mon_h = monitor_size[1] as f64;
    if mon_w <= 0.0 || mon_h <= 0.0 || src.width == 0 || src.height == 0 {
        return Err("capture: empty source frame".into());
    }
    if src.width == monitor_size[0] && src.height == monitor_size[1] {
        if (region[0] - origin[0]).abs() < 0.5
            && (region[1] - origin[1]).abs() < 0.5
            && (region[2] - mon_w).abs() < 0.5
            && (region[3] - mon_h).abs() < 0.5
        {
            return Ok(src.clone());
        }
        return crop(src, origin, region);
    }
    if (region[0] - origin[0]).abs() < 0.5
        && (region[1] - origin[1]).abs() < 0.5
        && (region[2] - mon_w).abs() < 0.5
        && (region[3] - mon_h).abs() < 0.5
    {
        return Ok(src.clone());
    }
    let sx = src.width as f64 / mon_w;
    let sy = src.height as f64 / mon_h;
    let scaled_local = [
        (region[0] - origin[0]) * sx,
        (region[1] - origin[1]) * sy,
        region[2] * sx,
        region[3] * sy,
    ];
    let [x, y, w, h] = clamp_rect(scaled_local, src.width, src.height).ok_or("capture: region outside the display")?;
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * src.width as usize + x as usize) * 4;
        data.extend_from_slice(&src.data[start..start + w as usize * 4]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

/// Black out `rects` (global pixels) in `img`, which covers `region` at either
/// native or GPU-downscaled resolution. When downscaled, pads conservatively
/// outward by 1 pixel on each edge so password fields can never be under-masked.
pub fn mask_scaled(img: &mut Bgra, region: [f64; 4], rects: &[[f64; 4]]) {
    if rects.is_empty() || region[2] <= 0.0 || region[3] <= 0.0 || img.width == 0 || img.height == 0 {
        return;
    }
    let sx = img.width as f64 / region[2];
    let sy = img.height as f64 / region[3];
    if (sx - 1.0).abs() < 1e-4 && (sy - 1.0).abs() < 1e-4 {
        mask(img, region, rects);
        return;
    }
    let extra = 1.0;
    for r in rects {
        if !r.iter().all(|v| v.is_finite()) || r[2] <= 0.0 || r[3] <= 0.0 {
            continue;
        }
        let local = [
            (r[0] - region[0] - SECRET_PAD) * sx - extra,
            (r[1] - region[1] - SECRET_PAD) * sy - extra,
            (r[2] + 2.0 * SECRET_PAD) * sx + 2.0 * extra,
            (r[3] + 2.0 * SECRET_PAD) * sy + 2.0 * extra,
        ];
        let Some([x, y, w, h]) = clamp_rect(local, img.width, img.height) else {
            continue;
        };
        for row in y..y + h {
            let start = (row as usize * img.width as usize + x as usize) * 4;
            for px in img.data[start..start + w as usize * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
}

/// One captured window of the target: its pixels and where they sit
/// (global pixels, top-left), and the parts of it the plan keeps.
pub struct Layer<'a> {
    pub image: &'a Bgra,
    pub origin: [f64; 2],
    pub keep: [f64; 4],
}

/// Private mode: a black frame of `region`, with each layer's own pixels
/// painted inside its `keep` rect, bottom layer first. Pixels from anything
/// but these per-window captures never enter it.
pub fn composite(region: [f64; 4], layers: &[Layer]) -> Bgra {
    let w = region[2].round().max(1.0) as u32;
    let h = region[3].round().max(1.0) as u32;
    let mut out = Bgra::black(w, h);
    for l in layers {
        let local = [l.keep[0] - region[0], l.keep[1] - region[1], l.keep[2], l.keep[3]];
        let Some([x, y, kw, kh]) = clamp_rect(local, w, h) else {
            continue;
        };
        // Find contiguous source columns, then reuse each span across rows.
        let src_x = |ox: u32| region[0] + ox as f64 - l.origin[0];
        let mut ox = x;
        while ox < x + kw {
            let gx = src_x(ox);
            if !(0.0..l.image.width as f64).contains(&gx) {
                ox += 1;
                continue;
            }
            let sx = gx as u32;
            // Usually one run. With fractional origins the global-to-window
            // calculation can repeat or skip a column at a rounding boundary.
            let limit = (x + kw - ox).min(l.image.width - sx);
            let len = (1..limit).find(|&i| src_x(ox + i) as u32 != sx + i).unwrap_or(limit);
            let bytes = len as usize * 4;
            for oy in y..y + kh {
                let gy = region[1] + oy as f64 - l.origin[1];
                if !(0.0..l.image.height as f64).contains(&gy) {
                    continue;
                }
                let s = (gy as usize * l.image.width as usize + sx as usize) * 4;
                let d = (oy as usize * w as usize + ox as usize) * 4;
                let src = &l.image.data[s..s + bytes];
                let dst = &mut out.data[d..d + bytes];
                for (to, from) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    to[..3].copy_from_slice(&from[..3]); // keep the frame opaque
                }
            }
            ox += len;
        }
    }
    out
}

/// Password fields are blacked out this far past their bounds so a focus ring,
/// caret, DPI rounding edge, or Windows "show password" icon stays hidden too.
pub const SECRET_PAD: f64 = 4.0;

/// Black out `rects` (global pixels) in `img`, whose top-left pixel is the
/// top-left of `region`: password fields, before the frame is encoded. Each
/// valid rect grows by [`SECRET_PAD`] to whole pixels; empty, non-finite, or
/// out-of-frame rects are ignored.
pub fn mask(img: &mut Bgra, region: [f64; 4], rects: &[[f64; 4]]) {
    for r in rects {
        if !r.iter().all(|v| v.is_finite()) || r[2] <= 0.0 || r[3] <= 0.0 {
            continue;
        }
        let local = [
            r[0] - region[0] - SECRET_PAD,
            r[1] - region[1] - SECRET_PAD,
            r[2] + 2.0 * SECRET_PAD,
            r[3] + 2.0 * SECRET_PAD,
        ];
        let Some([x, y, w, h]) = clamp_rect(local, img.width, img.height) else {
            continue;
        };
        for row in y..y + h {
            let start = (row as usize * img.width as usize + x as usize) * 4;
            for px in img.data[start..start + w as usize * 4].chunks_exact_mut(4) {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
}

// At 3840x2160 or 2160x3840 the default cap gives exact 2x2 boxes. Add all four
// samples before dividing so the box filter rounds only once (#689).
fn half_size(src: &Bgra, width: u32, height: u32) -> Bgra {
    let mut data = vec![0u8; width as usize * height as usize * 4];
    let stride = src.width as usize * 4;
    for (y, row) in data.chunks_exact_mut(width as usize * 4).enumerate() {
        let start = 2 * y * stride;
        let (top, bottom) = src.data[start..start + 2 * stride].split_at(stride);
        let boxes = top.chunks_exact(8).zip(bottom.chunks_exact(8));
        for ((a, b), pixel) in boxes.zip(row.chunks_exact_mut(4)) {
            for c in 0..4 {
                let sum = a[c] as u16 + a[c + 4] as u16 + b[c] as u16 + b[c + 4] as u16;
                pixel[c] = (sum / 4) as u8;
            }
        }
    }
    Bgra { width, height, data }
}

/// Scale down to at most `max_width` wide (box filter), keeping the aspect.
pub fn downscale(src: Bgra, max_width: u32) -> Bgra {
    if src.width <= max_width {
        return src;
    }
    let w = max_width;
    let h = ((src.height as u64 * w as u64) / src.width as u64).max(1) as u32;
    resize(src, w, h)
}

// Round shared box edges to the nearest pixel boundary, keeping exact
// ties on the lower side (#2561). Flooring both edges can exclude the pixel at
// the box centre, where Mapping::to_global puts a click. For example,
// shrinking 4 pixels to 3 should sample [0], [1, 2], [3].
fn box_edge(i: u32, source: u32, target: u32) -> u64 {
    (i as u64 * source as u64 + (target as u64 - 1) / 2) / target as u64
}

fn resize(src: Bgra, w: u32, h: u32) -> Bgra {
    if src.width as u64 == 2 * w as u64 && src.height as u64 == 2 * h as u64 {
        return half_size(&src, w, h);
    }
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h {
        let y0 = box_edge(y, src.height, h);
        let y1 = box_edge(y + 1, src.height, h);
        for x in 0..w {
            let x0 = box_edge(x, src.width, w);
            let x1 = box_edge(x + 1, src.width, w);
            let mut acc = [0u64; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = src.px(sx as u32, sy as u32);
                    for c in 0..4 {
                        acc[c] += p[c] as u64;
                    }
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            let i = (y as usize * w as usize + x as usize) * 4;
            for c in 0..4 {
                data[i + c] = (acc[c] / n) as u8;
            }
        }
    }
    Bgra {
        width: w,
        height: h,
        data,
    }
}

/// 24-bit BGR rows (GUID_WICPixelFormat24bppBGR), each padded to 4 bytes.
/// Returns the stride and the buffer.
pub fn to_bgr24(src: &Bgra) -> (u32, Vec<u8>) {
    let stride = (src.width as usize * 3).div_ceil(4) * 4;
    let mut out = vec![0u8; stride * src.height as usize];
    for y in 0..src.height as usize {
        for x in 0..src.width as usize {
            let s = (y * src.width as usize + x) * 4;
            let d = y * stride + x * 3;
            out[d..d + 3].copy_from_slice(&src.data[s..s + 3]);
        }
    }
    (stride as u32, out)
}

/// Capture backend policy selected by `--capture` or `FREEFALL_CAPTURE`.
///
/// The default is `Wgc` (`Windows.Graphics.Capture`), which draws Windows'
/// yellow capture border around the shared surface and supports Private mode.
/// Non-WGC modes (`Fallback`, `Dxgi`, `Gdi`) are opt-in and **full-screen only**:
/// Windows draws no yellow border for them, and Private mode always fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaptureMode {
    #[default]
    Wgc,
    /// Prefer WGC (yellow border); if unavailable on a desktop session, fall
    /// back to DXGI Desktop Duplication and then GDI BitBlt (full screen only).
    Fallback,
    /// Explicitly use DXGI Desktop Duplication (full screen only).
    Dxgi,
    /// Explicitly use GDI BitBlt (full screen only).
    Gdi,
}

impl CaptureMode {
    pub fn parse(value: &str) -> Option<CaptureMode> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "wgc" | "default" => Some(CaptureMode::Wgc),
            "fallback" | "auto" => Some(CaptureMode::Fallback),
            "dxgi" => Some(CaptureMode::Dxgi),
            "gdi" => Some(CaptureMode::Gdi),
            _ => None,
        }
    }

    pub fn from_env() -> CaptureMode {
        std::env::var("FREEFALL_CAPTURE")
            .ok()
            .and_then(|v| Self::parse(&v))
            .unwrap_or(CaptureMode::Wgc)
    }

    /// True when this mode may capture without Windows' yellow capture border.
    pub fn may_omit_yellow_border(self) -> bool {
        !matches!(self, CaptureMode::Wgc)
    }
}

/// Concrete Windows capture backend selected by [`select_capture_backend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackend {
    Wgc,
    Dxgi,
    Gdi,
}

/// Encode a Windows executable path the way `CapabilityAccessManager` names
/// per-app subkeys under `ConsentStore\<capability>\NonPackaged\`: normalize
/// `\\?\` and `\\?\UNC\` extended prefixes and replace path separators with `#`.
pub fn encode_nonpackaged_exe_key(exe_path: &str) -> Option<String> {
    let trimmed = exe_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip extended-length prefixes before trimming trailing separators so bare
    // `\\?\` and `\\?\UNC\` never fall through as valid keys, and compare bytes
    // so multi-byte UTF-8 paths (e.g. CJK folders) can never panic on slicing.
    let (is_unc, body) = if trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"\\?\UNC\"))
    {
        (true, &trimmed[8..])
    } else if trimmed.eq_ignore_ascii_case(r"\\?\UNC") || trimmed == r"\\?" {
        return None;
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        (false, rest)
    } else if let Some(rest) = trimmed.strip_prefix(r"\\").or_else(|| trimmed.strip_prefix("//")) {
        (true, rest)
    } else {
        (false, trimmed)
    };
    let cleaned = body.trim_matches(['\\', '/']);
    if cleaned.is_empty() {
        return None;
    }
    let encoded = cleaned.replace(['\\', '/'], "#");
    Some(if is_unc { format!("##{encoded}") } else { encoded })
}

/// Group Policy (`HKLM/HKCU\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy`)
/// DWORD value name corresponding to a Windows privacy capability (`2` = Force Deny).
pub fn app_privacy_policy_value_name(capability: &str) -> Option<&'static str> {
    match capability {
        "graphicsCaptureProgrammatic" => Some("LetAppsAccessGraphicsCaptureProgrammatic"),
        "graphicsCaptureWithoutBorder" => Some("LetAppsAccessGraphicsCaptureWithoutBorder"),
        "microphone" => Some("LetAppsAccessMicrophone"),
        _ => None,
    }
}

/// Snapshot of Windows Privacy & Group Policy settings for a capability
/// (e.g. `graphicsCaptureProgrammatic` or `microphone`), evaluated purely in
/// OS-neutral code so every denial path is unit-tested on any OS.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConsentSnapshot<'a> {
    /// `HKLM\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy\<LetAppsAccess*>` (`REG_DWORD`: `2` = Force Deny).
    pub group_policy_hklm: Option<u32>,
    /// `HKCU\SOFTWARE\Policies\Microsoft\Windows\AppPrivacy\<LetAppsAccess*>` (`REG_DWORD`: `2` = Force Deny).
    pub group_policy_hkcu: Option<u32>,
    /// `HKLM\...\ConsentStore\<capability>\Value`.
    pub hklm: Option<&'a str>,
    /// `HKLM\...\ConsentStore\<capability>\NonPackaged\Value`.
    pub hklm_nonpackaged: Option<&'a str>,
    /// `HKLM\...\ConsentStore\<capability>\NonPackaged\<encoded-exe-path>\Value`.
    pub hklm_app: Option<&'a str>,
    /// `HKCU\...\ConsentStore\<capability>\Value`.
    pub hkcu: Option<&'a str>,
    /// `HKCU\...\ConsentStore\<capability>\NonPackaged\Value`.
    pub hkcu_nonpackaged: Option<&'a str>,
    /// `HKCU\...\ConsentStore\<capability>\NonPackaged\<encoded-exe-path>\Value`.
    pub hkcu_app: Option<&'a str>,
}

/// Which Windows Privacy / Group Policy layer explicitly denied a capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentDenial {
    GroupPolicy,
    MachineConsent,
    UserConsent,
    AppConsent,
}

impl ConsentDenial {
    pub fn capture_message(self) -> &'static str {
        match self {
            ConsentDenial::GroupPolicy => {
                "capture: Windows screen capture is disabled by Group Policy \
                 (HKLM/HKCU\\SOFTWARE\\Policies\\Microsoft\\Windows\\AppPrivacy\\LetAppsAccessGraphicsCaptureProgrammatic = 2); \
                 contact your administrator or clear the policy before running Freefall"
            }
            ConsentDenial::MachineConsent => {
                "capture: Windows screen capture permission is turned off for this PC \
                 (HKLM CapabilityAccessManager ConsentStore graphicsCaptureProgrammatic is Deny); \
                 enable it in Settings > Privacy & security (ms-settings:privacy-graphicscaptureprogrammatic) \
                 before running Freefall"
            }
            ConsentDenial::UserConsent => {
                "capture: Windows screen capture permission is turned off in Settings > Privacy & security \
                 (graphicsCaptureProgrammatic is denied; open ms-settings:privacy-graphicscaptureprogrammatic \
                 and allow desktop apps) before running Freefall"
            }
            ConsentDenial::AppConsent => {
                "capture: Windows screen capture permission is turned off for this Freefall executable \
                 (NonPackaged graphicsCaptureProgrammatic is Deny); enable it in Settings > Privacy & security \
                 (ms-settings:privacy-graphicscaptureprogrammatic) before running Freefall"
            }
        }
    }
}

/// Evaluate a [`ConsentSnapshot`] fail-closed across Group Policy (`HKLM` and
/// `HKCU`), machine-wide, user-wide, and per-app NonPackaged ConsentStore values.
pub fn evaluate_consent(snapshot: ConsentSnapshot<'_>) -> Result<(), ConsentDenial> {
    let denied = |v: Option<&str>| v.is_some_and(|s| s.trim().eq_ignore_ascii_case("Deny"));
    if snapshot.group_policy_hklm == Some(2) || snapshot.group_policy_hkcu == Some(2) {
        return Err(ConsentDenial::GroupPolicy);
    }
    if denied(snapshot.hklm) || denied(snapshot.hklm_nonpackaged) {
        return Err(ConsentDenial::MachineConsent);
    }
    if denied(snapshot.hkcu) || denied(snapshot.hkcu_nonpackaged) {
        return Err(ConsentDenial::UserConsent);
    }
    if denied(snapshot.hklm_app) || denied(snapshot.hkcu_app) {
        return Err(ConsentDenial::AppConsent);
    }
    Ok(())
}

/// True when a Windows capture error indicates `E_ACCESSDENIED` (`0x80070005`)
/// or a missing WinRT capability declaration.
pub fn is_access_denied_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("0x80070005")
        || lower.contains("e_accessdenied")
        || lower.contains("access is denied")
        || lower.contains("appropriate capability")
}

const ACCESS_DENIED_CHECKLIST: &str = "Check Settings > Privacy & security \
     (ms-settings:privacy-graphicscaptureprogrammatic), AppPrivacy Group Policy, \
     endpoint/antivirus screen-capture protection, or whether Freefall was launched \
     from a restricted/RDP session";

/// True when a Windows.Graphics.Capture error indicates `E_INVALIDARG`
/// (`0x80070057`), which Windows 10 22H2 returns from `CreateForWindow` for
/// secondary tool windows, owned popups, and IME overlays (#2538).
pub fn is_invalid_arg_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("0x80070057")
        || lower.contains("e_invalidarg")
        || lower.contains("parameter is incorrect")
        || msg.contains("参数错误")
}

/// Decide the outcome of a Private-mode per-window capture loop (#2538).
///
/// Skipping an uncapturable secondary/popup window that rejected
/// `CreateForWindow` with `E_INVALIDARG` (`0x80070057`) is allowed only when
/// at least one other window belonging to the bound target was captured.
/// When zero windows were captured, Private mode always fails closed with the
/// real error and never falls back to full-screen capture.
pub fn private_capture_error(
    captured_layers: usize,
    skipped_invalid_arg: usize,
    last_invalid_arg: Option<String>,
) -> Result<(), String> {
    if captured_layers > 0 {
        return Ok(());
    }
    if skipped_invalid_arg > 0
        && let Some(err) = last_invalid_arg
    {
        return Err(err);
    }
    Err("capture: no window of the target app on screen".into())
}

fn wgc_unavailable_detail(session: Option<u32>, supported: &Result<bool, String>) -> Option<String> {
    if session == Some(0) {
        return Some(
            "this process runs in Windows session 0 (an SSH or service logon), which has no desktop \
             to capture; run freefall-windows from a signed-in desktop session, or use --fake"
                .into(),
        );
    }
    match supported {
        Ok(true) => None,
        Ok(false) => Some(
            "Windows.Graphics.Capture is not supported on this display or session \
             (requires Windows 10 1903+ with a WDDM display driver/DWM compositor)"
                .into(),
        ),
        Err(e) if is_access_denied_error(e) => Some(format!(
            "Windows denied Windows.Graphics.Capture ({e}). {ACCESS_DENIED_CHECKLIST}"
        )),
        Err(e) => Some(format!("Windows.Graphics.Capture is unavailable: {e}")),
    }
}

/// Enrich a runtime Windows.Graphics.Capture `E_ACCESSDENIED` (`0x80070005`)
/// failure with actionable privacy/policy/fallback guidance. Non-access-denied
/// errors are returned unchanged, and Private mode never suggests fallback.
pub fn annotate_wgc_runtime_error(err: String, private: bool) -> String {
    if !is_access_denied_error(&err) || err.contains("ms-settings:privacy-graphicscaptureprogrammatic") {
        return err;
    }
    if private {
        format!(
            "{err}. {ACCESS_DENIED_CHECKLIST} \
             (Private mode requires Windows.Graphics.Capture and never falls back to full-screen capture)"
        )
    } else {
        format!(
            "{err}. {ACCESS_DENIED_CHECKLIST}; \
             if not blocked by Windows privacy policy, pass --capture=fallback for full-screen capture \
             without the Windows yellow border"
        )
    }
}

/// Why Windows.Graphics.Capture cannot start, or None when it can.
/// `session` is this process's Windows session id; `supported` is what
/// `GraphicsCaptureSession::IsSupported` returned. Session 0 (an SSH or
/// service logon) has no desktop and no DWM, so the call fails there with
/// "the specified service is not installed": that is not an old Windows.
pub fn capture_unavailable(session: Option<u32>, supported: Result<bool, String>) -> Option<String> {
    let detail = wgc_unavailable_detail(session, &supported)?;
    if session == Some(0) {
        return Some(format!("capture: {detail}"));
    }
    match supported {
        Err(ref e) if is_access_denied_error(e) => Some(format!(
            "capture: {detail}; if not blocked by Windows privacy policy, \
             pass --capture=fallback for full-screen capture without the Windows yellow border"
        )),
        _ => Some(format!(
            "capture: {detail}; for full-screen capture without the Windows yellow border, pass --capture=fallback"
        )),
    }
}

/// Choose the Windows capture backend from OS-neutral inputs so every guard is
/// unit-tested on any OS.
///
/// Security invariants:
/// - Session 0 (SSH/service) always fails closed, even with `--capture=fallback`.
/// - Explicit OS privacy/policy denial (`AppPrivacy` Force Deny or `ConsentStore`
///   `Deny`) always fails closed so fallback capture never bypasses Windows Privacy.
/// - Private mode (`private == true`) requires WGC and NEVER falls back to
///   full-screen capture.
pub fn select_capture_backend(
    mode: CaptureMode,
    session: Option<u32>,
    consent_allowed: bool,
    supported: Result<bool, String>,
    private: bool,
) -> Result<CaptureBackend, String> {
    let consent = if consent_allowed {
        Ok(())
    } else {
        Err(ConsentDenial::UserConsent)
    };
    select_capture_backend_with_consent(mode, session, consent, supported, private)
}

/// True when startup should probe `GraphicsCaptureSession::IsSupported()`.
/// Skips touching WinRT / `GraphicsCapture.dll` whenever Session 0, an explicit
/// privacy/GPO denial, or an explicit `--capture=dxgi|gdi` mode already decides
/// the outcome (or fails closed).
pub fn should_probe_wgc(mode: CaptureMode, session: Option<u32>, consent_ok: bool) -> bool {
    session != Some(0) && consent_ok && !matches!(mode, CaptureMode::Dxgi | CaptureMode::Gdi)
}

/// Same as [`select_capture_backend`], preserving the exact [`ConsentDenial`]
/// layer in the fail-closed error message.
pub fn select_capture_backend_with_consent(
    mode: CaptureMode,
    session: Option<u32>,
    consent: Result<(), ConsentDenial>,
    supported: Result<bool, String>,
    private: bool,
) -> Result<CaptureBackend, String> {
    if session == Some(0) {
        return Err(capture_unavailable(session, Ok(false)).unwrap());
    }
    if let Err(denial) = consent {
        return Err(denial.capture_message().into());
    }
    if private {
        if matches!(mode, CaptureMode::Dxgi | CaptureMode::Gdi) {
            return Err(
                "capture: Private mode requires Windows.Graphics.Capture (--capture=dxgi/gdi is full screen only)"
                    .into(),
            );
        }
        if let Some(detail) = wgc_unavailable_detail(session, &supported) {
            return Err(format!(
                "capture: Private mode requires Windows.Graphics.Capture and never falls back to full-screen \
                 capture ({detail})"
            ));
        }
        return Ok(CaptureBackend::Wgc);
    }
    match mode {
        CaptureMode::Wgc => match capture_unavailable(session, supported) {
            None => Ok(CaptureBackend::Wgc),
            Some(why) => Err(why),
        },
        CaptureMode::Fallback => match supported {
            Ok(true) => Ok(CaptureBackend::Wgc),
            Ok(false) | Err(_) => Ok(CaptureBackend::Dxgi),
        },
        CaptureMode::Dxgi => Ok(CaptureBackend::Dxgi),
        CaptureMode::Gdi => Ok(CaptureBackend::Gdi),
    }
}

/// Rotate a raw DXGI Desktop Duplication surface back to upright desktop
/// coordinates according to `DXGI_MODE_ROTATION` (`0`, `90`, `180`, `270`
/// degrees clockwise). Pure BGRA helper tested on any OS.
pub fn unrotate_bgra(src: &Bgra, rotation_cw_deg: u16) -> Bgra {
    let (sw, sh) = (src.width as usize, src.height as usize);
    let Some(byte_len) = sw.checked_mul(sh).and_then(|px| px.checked_mul(4)) else {
        return src.clone();
    };
    if sw == 0 || sh == 0 || src.data.len() < byte_len {
        return src.clone();
    }
    match rotation_cw_deg {
        90 => {
            let (dw, dh) = (sh, sw);
            let mut data = vec![0u8; byte_len];
            for dy in 0..dh {
                for dx in 0..dw {
                    let sx = dy;
                    let sy = sh - 1 - dx;
                    let s = (sy * sw + sx) * 4;
                    let d = (dy * dw + dx) * 4;
                    data[d..d + 4].copy_from_slice(&src.data[s..s + 4]);
                }
            }
            Bgra {
                width: dw as u32,
                height: dh as u32,
                data,
            }
        }
        180 => {
            let mut data = vec![0u8; byte_len];
            for dy in 0..sh {
                for dx in 0..sw {
                    let sx = sw - 1 - dx;
                    let sy = sh - 1 - dy;
                    let s = (sy * sw + sx) * 4;
                    let d = (dy * sw + dx) * 4;
                    data[d..d + 4].copy_from_slice(&src.data[s..s + 4]);
                }
            }
            Bgra {
                width: src.width,
                height: src.height,
                data,
            }
        }
        270 => {
            let (dw, dh) = (sh, sw);
            let mut data = vec![0u8; byte_len];
            for dy in 0..dh {
                for dx in 0..dw {
                    let sx = sw - 1 - dy;
                    let sy = dx;
                    let s = (sy * sw + sx) * 4;
                    let d = (dy * dw + dx) * 4;
                    data[d..d + 4].copy_from_slice(&src.data[s..s + 4]);
                }
            }
            Bgra {
                width: dw as u32,
                height: dh as u32,
                data,
            }
        }
        _ => src.clone(),
    }
}

/// Orient a raw DXGI Desktop Duplication texture to upright desktop pixels.
///
/// Most display drivers deliver the unrotated panel buffer (e.g. `1920x1080`
/// for a `1080x1920` portrait monitor with `ROTATE90`), which needs
/// [`unrotate_bgra`]. Some WDDM drivers pre-rotate the duplicated texture so
/// its dimensions already match the monitor's upright `expected_size`: for
/// 90°/270° non-square monitors, avoid double-rotating when `src` already has
/// `expected_size`.
pub fn orient_dxgi_frame(src: &Bgra, rotation_cw_deg: u16, expected_size: [u32; 2]) -> Bgra {
    match rotation_cw_deg {
        90 | 270
            if expected_size[0] != expected_size[1]
                && src.width == expected_size[0]
                && src.height == expected_size[1] =>
        {
            src.clone()
        }
        _ => unrotate_bgra(src, rotation_cw_deg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_capture_frames_have_no_pixels() {
        assert!(!has_pixels(0, 720));
        assert!(!has_pixels(1280, 0));
        assert!(!has_pixels(-1, -1));
        assert!(has_pixels(1280, 720));
    }

    #[test]
    fn fit_caps_the_height_of_portrait_frames() {
        // Capping only the width left the longer edge over the limit.
        for ((w, h), want) in [
            ((2160, 3840), (1080, 1920)), // was 1920x3413
            ((1600, 2560), (1200, 1920)), // was sent as it is
            ((1920, 2880), (1280, 1920)), // was sent as it is
            ((1, 2160), (1, 1920)),       // width cannot shrink any further
            ((2, 4096), (1, 1920)),
            ((1001, 3000), (640, 1920)), // round only the short edge
        ] {
            let out = fit(Bgra::black(w, h), MAX_EDGE);
            assert_eq!((out.width, out.height), want, "{w}x{h}");
        }
        // Landscape frames keep the size the width cap gave them.
        for ((w, h), want) in [
            ((3840, 2160), (1920, 1080)),
            ((3440, 1440), (1920, 803)),
            ((1920, 1080), (1920, 1080)),
            ((1080, 1920), (1080, 1920)),
        ] {
            let out = fit(Bgra::black(w, h), MAX_EDGE);
            assert_eq!((out.width, out.height), want, "{w}x{h}");
        }
    }

    #[test]
    fn fit_averages_rows_even_when_the_width_cannot_shrink() {
        let mut strip = Bgra::black(1, 4);
        for (i, px) in strip.data.chunks_exact_mut(4).enumerate() {
            px[0] = 20 * i as u8;
        }
        let out = fit(strip, 2);
        assert_eq!((out.width, out.height), (1, 2));
        assert_eq!(out.data, [10, 0, 0, 255, 50, 0, 0, 255]);
    }

    #[test]
    fn fitted_pixels_include_the_desktop_pixel_a_click_reaches() {
        for (w, h, x, y) in [(2560, 1, 1000, 0), (1, 2560, 0, 1000)] {
            let mut src = Bgra::black(w, h);
            let region = [-2560.0, -1440.0, w as f64, h as f64];
            let fitted = fit(src.clone(), MAX_EDGE);
            let (gx, gy) = freefall_client_core::plan::Mapping {
                region,
                frame: [fitted.width, fitted.height],
            }
            .to_global(x, y)
            .unwrap();
            let sx = (gx.floor() - region[0]) as u32;
            let sy = (gy.floor() - region[1]) as u32;
            src.data[((sy * w + sx) * 4) as usize] = 240;
            let out = fit(src, MAX_EDGE);
            assert_eq!(out.px(x as u32, y as u32)[0], 120, "{w}x{h}");
        }
    }

    #[test]
    fn half_size_averages_all_four_channels_once_per_box() {
        let mut src = Bgra::black(4, 4);
        for (i, pixel) in src.data.chunks_exact_mut(4).enumerate() {
            let v = i as u8;
            pixel.copy_from_slice(&[v, 255 - v, 255, v * 13]);
        }
        src.data[5 * 4] = 7;
        let small = downscale(src, 2);
        assert_eq!((small.width, small.height), (2, 2));
        assert_eq!(
            small.data,
            [3, 252, 255, 32, 4, 250, 255, 58, 10, 244, 255, 136, 12, 242, 255, 162]
        );
    }

    #[test]
    fn almost_half_size_includes_the_last_row_and_column() {
        for (w, h, expected) in [(3, 4, 63), (4, 5, 42), (5, 5, 28)] {
            let mut src = Bgra::black(w, h);
            let last = src.data.len() - 4;
            src.data[last] = 255;
            let small = downscale(src, 2);
            assert_eq!((small.width, small.height), (2, 2));
            assert_eq!(small.data[12], expected);
        }
    }

    #[test]
    fn fit_averages_exact_portrait_boxes_but_keeps_an_odd_edge() {
        for (width, expected) in [(4, [63, 32, 1, 255]), (5, [42, 21, 0, 255])] {
            let mut src = Bgra::black(width, 6);
            let last = src.data.len() - 4;
            src.data[last..].copy_from_slice(&[255, 128, 4, 255]);
            let out = fit(src, 3);
            assert_eq!((out.width, out.height), (2, 3));
            assert_eq!(&out.data[20..], &expected);
        }
    }

    #[test]
    fn fit_keeps_both_edges_within_the_cap_and_the_aspect() {
        for w in 1..=40 {
            for h in 1..=40 {
                let src = Bgra::black(w, h);
                let out = fit(src.clone(), 16);
                let got = format!("{w}x{h} -> {}x{}", out.width, out.height);
                if w.max(h) <= 16 {
                    assert_eq!(out, src, "{got}");
                    continue;
                }
                if h <= w {
                    assert_eq!(out, downscale(src, 16), "{got}");
                }
                assert_eq!(out.width.max(out.height), 16, "{got}");
                assert!(out.width.min(out.height) >= 1, "{got}");
                let skew = (out.width * h).abs_diff(out.height * w);
                assert!(skew <= w.max(h), "{got}");
            }
        }
    }

    fn solid(w: u32, h: u32, bgr: [u8; 3]) -> Bgra {
        let mut b = Bgra::black(w, h);
        for px in b.data.chunks_exact_mut(4) {
            px[..3].copy_from_slice(&bgr);
        }
        b
    }

    #[test]
    fn readback_strips_row_padding() {
        let mut rows = vec![0u8; 2 * 16];
        rows[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        rows[16..24].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let b = Bgra::from_rows(2, 2, 16, &rows).unwrap();
        assert_eq!(b.data, (1..=16).collect::<Vec<u8>>());
        assert!(Bgra::from_rows(2, 2, 4, &rows).is_err());
        assert!(Bgra::from_rows(2, 3, 16, &rows).is_err());
    }

    #[test]
    fn crop_takes_the_region_from_a_display_with_an_origin() {
        let mut d = solid(4, 2, [0, 0, 0]);
        let (x, y, width) = (3, 1, 4);
        d.data[(y * width + x) * 4] = 77; // pixel (3, 1)
        let c = crop(&d, [-4.0, 0.0], [-1.0, 1.0, 1.0, 1.0]).unwrap();
        assert_eq!((c.width, c.height, c.data[0]), (1, 1, 77));
        assert!(crop(&d, [0.0, 0.0], [10.0, 10.0, 5.0, 5.0]).is_err());
    }

    #[test]
    fn composite_holds_only_the_target_windows_on_black() {
        let red = solid(4, 4, [0, 0, 255]);
        let blue = solid(4, 4, [255, 0, 0]);
        // Region 10x6 at (100, 100). Red window at (101, 101), blue at (104, 102) on top of it.
        let layers = [
            Layer {
                image: &red,
                origin: [101.0, 101.0],
                keep: [101.0, 101.0, 4.0, 4.0],
            },
            Layer {
                image: &blue,
                origin: [104.0, 102.0],
                keep: [104.0, 102.0, 4.0, 4.0],
            },
        ];
        let out = composite([100.0, 100.0, 10.0, 6.0], &layers);
        let at = |x: usize, y: usize| out.data[(y * 10 + x) * 4..(y * 10 + x) * 4 + 3].to_vec();
        assert_eq!((out.width, out.height), (10, 6));
        assert_eq!(at(0, 0), vec![0, 0, 0], "padding is black");
        assert_eq!(at(1, 1), vec![0, 0, 255]);
        assert_eq!(at(4, 2), vec![255, 0, 0], "upper window wins");
        assert_eq!(at(9, 0), vec![0, 0, 0]);
        // A keep rect larger than the capture: the uncaptured part stays black.
        let small = solid(1, 1, [9, 9, 9]);
        let out = composite(
            [0.0, 0.0, 3.0, 1.0],
            &[Layer {
                image: &small,
                origin: [0.0, 0.0],
                keep: [0.0, 0.0, 3.0, 1.0],
            }],
        );
        assert_eq!(&out.data[..3], &[9, 9, 9]);
        assert_eq!(&out.data[4..7], &[0, 0, 0]);
    }

    #[test]
    fn composite_keeps_lower_pixels_outside_the_upper_capture() {
        let region = [-3.0, -1.0, 5.0, 3.0];
        let lower = solid(5, 3, [9, 7, 8]);
        let mut upper = solid(3, 2, [0, 7, 8]);
        for (i, pixel) in upper.data.chunks_exact_mut(4).enumerate() {
            pixel[0] = i as u8 + 1;
            pixel[3] = 0;
        }
        // The upper window's keep rect is larger than its captured pixels.
        let layers = [
            Layer {
                image: &lower,
                origin: [-3.0, -1.0],
                keep: region,
            },
            Layer {
                image: &upper,
                origin: [-2.0, -1.0],
                keep: region,
            },
        ];
        let out = composite(region, &layers);
        let expected = [9, 1, 2, 3, 9, 9, 4, 5, 6, 9, 9, 9, 9, 9, 9];
        let pixels: Vec<_> = expected.into_iter().flat_map(|blue| [blue, 7, 8, 255]).collect();
        assert_eq!(out.data, pixels);
    }

    #[test]
    fn composite_keeps_the_pixel_mapping_at_fractional_origins() {
        let mut image = solid(7, 1, [0, 0, 0]);
        for (i, pixel) in image.data.chunks_exact_mut(4).enumerate() {
            pixel[0] = i as u8 + 1;
        }
        let layer = Layer {
            image: &image,
            origin: [0.1, 0.0],
            keep: [1.1, 0.0, 5.0, 1.0],
        };
        // At x=4, (0.1 + 4) - 0.1 rounds just below 4, repeating column 3.
        let out = composite([0.1, 0.0, 7.0, 1.0], &[layer]);
        let blue: Vec<_> = out.data.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(blue, [0, 2, 3, 4, 4, 6, 0]);
    }

    /// The per-pixel compositor `composite` replaced: one window lookup per
    /// pixel. The column runs must give the same bytes.
    fn composite_per_pixel(region: [f64; 4], layers: &[Layer]) -> Bgra {
        let w = region[2].round().max(1.0) as u32;
        let h = region[3].round().max(1.0) as u32;
        let mut out = Bgra::black(w, h);
        for l in layers {
            let local = [l.keep[0] - region[0], l.keep[1] - region[1], l.keep[2], l.keep[3]];
            let Some([x, y, kw, kh]) = clamp_rect(local, w, h) else {
                continue;
            };
            for oy in y..y + kh {
                for ox in x..x + kw {
                    let gx = region[0] + ox as f64 - l.origin[0];
                    let gy = region[1] + oy as f64 - l.origin[1];
                    if gx < 0.0 || gy < 0.0 || gx >= l.image.width as f64 || gy >= l.image.height as f64 {
                        continue;
                    }
                    let src = l.image.px(gx as u32, gy as u32);
                    let i = (oy as usize * w as usize + ox as usize) * 4;
                    out.data[i..i + 3].copy_from_slice(&src[..3]);
                }
            }
        }
        out
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A whole number in [-span, span] plus a fraction. Region and
        /// origins share these fractions, so global-to-window positions land
        /// just below or above whole columns as often as they do on screen.
        fn coord(&mut self, span: u64) -> f64 {
            const FRACTIONS: [f64; 8] = [0.0, 0.0, 0.1, 0.2, 0.25, 0.3, 0.7, 0.9];
            let whole = (self.next() % (2 * span + 1)) as f64 - span as f64;
            whole + FRACTIONS[(self.next() % 8) as usize]
        }
    }

    #[test]
    fn composite_matches_the_per_pixel_mapping_on_random_layouts() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..2_000 {
            let region = [
                r.coord(50),
                r.coord(50),
                r.coord(30).abs() + 1.0,
                r.coord(20).abs() + 1.0,
            ];
            let images: Vec<Bgra> = (0..1 + r.next() % 3)
                .map(|_| {
                    let (w, h) = (1 + r.next() % 40, 1 + r.next() % 30);
                    let data = (0..w * h * 4).map(|_| r.next() as u8).collect();
                    Bgra {
                        width: w as u32,
                        height: h as u32,
                        data,
                    }
                })
                .collect();
            let layers: Vec<Layer> = images
                .iter()
                .map(|image| Layer {
                    image,
                    origin: [r.coord(60), r.coord(60)],
                    keep: [r.coord(60), r.coord(60), r.coord(45).abs(), r.coord(45).abs()],
                })
                .collect();
            assert_eq!(
                composite(region, &layers).data,
                composite_per_pixel(region, &layers).data,
                "region {region:?}"
            );
        }
    }

    #[test]
    fn downscale_keeps_aspect_and_averages() {
        let mut b = solid(4, 2, [0, 0, 0]);
        b.data[0] = 200; // (0,0) blue 200
        let d = downscale(b.clone(), 2);
        assert_eq!((d.width, d.height), (2, 1));
        assert_eq!(d.data[0], 50, "four pixels averaged");
        assert_eq!(downscale(b.clone(), 1920), b, "small frames untouched");
    }

    #[test]
    fn bgr24_rows_are_padded_to_four_bytes() {
        let (stride, buf) = to_bgr24(&solid(3, 2, [1, 2, 3]));
        assert_eq!(stride, 12);
        assert_eq!(&buf[..9], &[1, 2, 3, 1, 2, 3, 1, 2, 3]);
        assert_eq!(buf.len(), 24);
    }

    #[test]
    fn capture_in_session_zero_names_the_session_not_the_windows_version() {
        let why = capture_unavailable(Some(0), Err("the specified service is not installed".into())).unwrap();
        assert!(why.contains("session 0"), "{why}");
        assert!(!why.contains("1903"), "{why}");
    }

    #[test]
    fn capture_reports_the_real_error_and_the_version_only_when_unsupported() {
        assert_eq!(capture_unavailable(Some(7), Ok(true)), None);
        assert_eq!(capture_unavailable(None, Ok(true)), None);
        assert!(capture_unavailable(Some(7), Ok(false)).unwrap().contains("1903"));
        let why = capture_unavailable(Some(7), Err("0x80070424".into())).unwrap();
        assert!(why.contains("0x80070424") && !why.contains("1903"), "{why}");
    }

    #[test]
    fn password_fields_are_blacked_out_with_a_margin() {
        let mut img = Bgra {
            width: 40,
            height: 20,
            data: vec![255; 40 * 20 * 4],
        };
        // A field at global (110, 105), 10x4; the region starts at (100, 100).
        mask(&mut img, [100.0, 100.0, 40.0, 20.0], &[[110.0, 105.0, 10.0, 4.0]]);
        let black = |img: &Bgra, x: u32, y: u32| {
            let i = ((y * 40 + x) * 4) as usize;
            img.data[i..i + 4] == [0, 0, 0, 255]
        };
        assert!(black(&img, 10, 5)); // inside
        assert!(black(&img, 6, 1)); // inside the margin
        assert!(!black(&img, 5, 1)); // outside it
        assert!(!black(&img, 24, 13));
        assert!(black(&img, 23, 12));
        // Off the image, empty, and NaN rects: nothing breaks, nothing painted.
        mask(
            &mut img,
            [100.0, 100.0, 40.0, 20.0],
            &[
                [500.0, 500.0, 10.0, 10.0],
                [130.0, 102.0, 0.0, 0.0],
                [f64::NAN, 0.0, 1.0, 1.0],
            ],
        );
        assert!(!black(&img, 30, 2));
    }

    #[test]
    fn select_capture_backend_enforces_privacy_consent_session_and_private_mode() {
        // Default WGC mode: succeeds when WGC works, fails with diagnostic + fallback hint otherwise.
        assert_eq!(
            select_capture_backend(CaptureMode::Wgc, Some(1), true, Ok(true), false),
            Ok(CaptureBackend::Wgc)
        );
        let err_unsupported = select_capture_backend(CaptureMode::Wgc, Some(1), true, Ok(false), false).unwrap_err();
        assert!(err_unsupported.contains("--capture=fallback"), "{err_unsupported}");
        let err_hr =
            select_capture_backend(CaptureMode::Wgc, Some(1), true, Err("0x80040154".into()), false).unwrap_err();
        assert!(
            err_hr.contains("0x80040154") && err_hr.contains("--capture=fallback"),
            "{err_hr}"
        );

        // Opt-in fallback mode: uses WGC when available, DXGI when WGC is unsupported/errored in full screen.
        assert_eq!(
            select_capture_backend(CaptureMode::Fallback, Some(1), true, Ok(true), false),
            Ok(CaptureBackend::Wgc)
        );
        assert_eq!(
            select_capture_backend(CaptureMode::Fallback, Some(1), true, Ok(false), false),
            Ok(CaptureBackend::Dxgi)
        );
        assert_eq!(
            select_capture_backend(CaptureMode::Fallback, Some(1), true, Err("0x80040154".into()), false),
            Ok(CaptureBackend::Dxgi)
        );
        assert_eq!(
            select_capture_backend(CaptureMode::Dxgi, Some(1), true, Ok(true), false),
            Ok(CaptureBackend::Dxgi)
        );
        assert_eq!(
            select_capture_backend(CaptureMode::Gdi, Some(1), true, Ok(false), false),
            Ok(CaptureBackend::Gdi)
        );

        // Session 0 always fails closed, even when fallback/gdi is requested.
        for mode in [
            CaptureMode::Wgc,
            CaptureMode::Fallback,
            CaptureMode::Dxgi,
            CaptureMode::Gdi,
        ] {
            let e = select_capture_backend(mode, Some(0), true, Ok(false), false).unwrap_err();
            assert!(e.contains("session 0"), "{mode:?}: {e}");
        }

        // Windows privacy denial always fails closed (never bypassed by fallback).
        for mode in [
            CaptureMode::Wgc,
            CaptureMode::Fallback,
            CaptureMode::Dxgi,
            CaptureMode::Gdi,
        ] {
            let e = select_capture_backend(mode, Some(1), false, Ok(true), false).unwrap_err();
            assert!(e.contains("graphicsCaptureProgrammatic"), "{mode:?}: {e}");
        }

        // Private mode NEVER falls back to full-screen capture.
        assert_eq!(
            select_capture_backend(CaptureMode::Fallback, Some(1), true, Ok(true), true),
            Ok(CaptureBackend::Wgc)
        );
        for mode in [
            CaptureMode::Wgc,
            CaptureMode::Fallback,
            CaptureMode::Dxgi,
            CaptureMode::Gdi,
        ] {
            let e = select_capture_backend(mode, Some(1), true, Ok(false), true).unwrap_err();
            assert!(e.contains("Private mode"), "{mode:?}: {e}");
        }
        assert!(
            select_capture_backend(CaptureMode::Dxgi, Some(1), true, Ok(true), true)
                .unwrap_err()
                .contains("Private mode")
        );
        assert!(
            select_capture_backend(CaptureMode::Gdi, Some(1), true, Ok(true), true)
                .unwrap_err()
                .contains("Private mode")
        );
    }

    #[test]
    fn unrotate_bgra_handles_all_dxgi_orientations() {
        // 3x2 raw image with distinct pixels:
        // (0,0)=1  (1,0)=2  (2,0)=3
        // (0,1)=4  (1,1)=5  (2,1)=6
        let mut data = Vec::new();
        for v in 1u8..=6 {
            data.extend_from_slice(&[v, v * 10, 0, 255]);
        }
        let src = Bgra {
            width: 3,
            height: 2,
            data,
        };
        let px = |img: &Bgra, x: u32, y: u32| img.data[((y * img.width + x) * 4) as usize];

        assert_eq!(unrotate_bgra(&src, 0), src);

        // 90° CW -> 2x3:
        // (0,0)=4 (1,0)=1
        // (0,1)=5 (1,1)=2
        // (0,2)=6 (1,2)=3
        let r90 = unrotate_bgra(&src, 90);
        assert_eq!((r90.width, r90.height), (2, 3));
        assert_eq!((px(&r90, 0, 0), px(&r90, 1, 0)), (4, 1));
        assert_eq!((px(&r90, 0, 1), px(&r90, 1, 1)), (5, 2));
        assert_eq!((px(&r90, 0, 2), px(&r90, 1, 2)), (6, 3));

        // 180° == two 90° rotations.
        let r180 = unrotate_bgra(&src, 180);
        assert_eq!(r180, unrotate_bgra(&r90, 90));

        // 270° CW is the inverse of 90° CW.
        let r270 = unrotate_bgra(&src, 270);
        assert_eq!((r270.width, r270.height), (2, 3));
        assert_eq!(unrotate_bgra(&r90, 270), src);
        assert_eq!(unrotate_bgra(&r270, 90), src);

        // orient_dxgi_frame rotates unrotated 3x2 panel buffers for a 2x3 portrait monitor,
        // but leaves already pre-rotated 2x3 WDDM buffers upright without double-rotating.
        assert_eq!(orient_dxgi_frame(&src, 90, [2, 3]), r90);
        assert_eq!(orient_dxgi_frame(&r90, 90, [2, 3]), r90);
        assert_eq!(orient_dxgi_frame(&r270, 270, [2, 3]), r270);
        assert_eq!(orient_dxgi_frame(&src, 180, [3, 2]), r180);

        // Malformed/overflow dimensions never panic.
        let malformed = Bgra {
            width: u32::MAX,
            height: 2,
            data: Vec::new(),
        };
        assert_eq!(unrotate_bgra(&malformed, 90), malformed);
    }

    #[test]
    fn encode_nonpackaged_exe_key_matches_windows_consent_store_format() {
        assert_eq!(
            encode_nonpackaged_exe_key(r"C:\Program Files\Freefall\bin\freefall-windows.exe").as_deref(),
            Some("C:#Program Files#Freefall#bin#freefall-windows.exe")
        );
        assert_eq!(
            encode_nonpackaged_exe_key(r"\\?\C:\Apps\alice\freefall.exe").as_deref(),
            Some("C:#Apps#alice#freefall.exe")
        );
        assert_eq!(
            encode_nonpackaged_exe_key(r"\\?\C:\Apps\中文用户\freefall.exe").as_deref(),
            Some("C:#Apps#中文用户#freefall.exe")
        );
        // Non-ASCII prefix shorter than 8 characters must never panic on UTF-8 boundaries.
        assert_eq!(
            encode_nonpackaged_exe_key(r"中文目录\freefall.exe").as_deref(),
            Some("中文目录#freefall.exe")
        );
        // Extended and standard UNC paths normalize identically (case-insensitive `UNC`).
        assert_eq!(
            encode_nonpackaged_exe_key(r"\\?\UNC\server\share\freefall.exe").as_deref(),
            Some("##server#share#freefall.exe")
        );
        assert_eq!(
            encode_nonpackaged_exe_key(r"\\?\unc\server\share\freefall.exe").as_deref(),
            Some("##server#share#freefall.exe")
        );
        assert_eq!(
            encode_nonpackaged_exe_key(r"\\server\share\freefall.exe").as_deref(),
            Some("##server#share#freefall.exe")
        );
        for empty in ["", "   ", r"\\?\", r"\\?", r"\\?\UNC\", r"\\?\UNC", r"\\", "//"] {
            assert_eq!(encode_nonpackaged_exe_key(empty), None, "input: {empty:?}");
        }
    }

    #[test]
    fn evaluate_consent_blocks_group_policy_machine_user_and_per_app_denials() {
        let allow = ConsentSnapshot {
            group_policy_hklm: Some(0),
            group_policy_hkcu: Some(0),
            hklm: Some("Allow"),
            hklm_nonpackaged: Some("Allow"),
            hklm_app: Some("Allow"),
            hkcu: Some("Allow"),
            hkcu_nonpackaged: Some("Allow"),
            hkcu_app: Some("Allow"),
        };
        assert_eq!(evaluate_consent(allow), Ok(()));
        assert_eq!(evaluate_consent(ConsentSnapshot::default()), Ok(()));

        // AppPrivacy Force Deny (=2) in HKLM or HKCU overrides everything and blocks fallback modes too.
        let gp_hklm = ConsentSnapshot {
            group_policy_hklm: Some(2),
            ..allow
        };
        assert_eq!(evaluate_consent(gp_hklm), Err(ConsentDenial::GroupPolicy));
        // HKLM = 0 ("User is in control") must NOT mask HKCU = 2 (Force Deny).
        let gp_hkcu = ConsentSnapshot {
            group_policy_hklm: Some(0),
            group_policy_hkcu: Some(2),
            ..allow
        };
        assert_eq!(evaluate_consent(gp_hkcu), Err(ConsentDenial::GroupPolicy));
        for mode in [
            CaptureMode::Wgc,
            CaptureMode::Fallback,
            CaptureMode::Dxgi,
            CaptureMode::Gdi,
        ] {
            let e = select_capture_backend_with_consent(mode, Some(1), evaluate_consent(gp_hklm), Ok(false), false)
                .unwrap_err();
            assert!(
                e.contains("LetAppsAccessGraphicsCaptureProgrammatic = 2"),
                "{mode:?}: {e}"
            );
        }

        // HKLM NonPackaged Deny blocks capture even when HKCU says Allow.
        assert_eq!(
            evaluate_consent(ConsentSnapshot {
                hklm_nonpackaged: Some("Deny"),
                ..allow
            }),
            Err(ConsentDenial::MachineConsent)
        );

        // Per-app NonPackaged\<exe> Deny (either HKLM or HKCU) fails closed even when global NonPackaged says Allow.
        assert_eq!(
            evaluate_consent(ConsentSnapshot {
                hklm_app: Some(" Deny "),
                ..allow
            }),
            Err(ConsentDenial::AppConsent)
        );
        let per_app = ConsentSnapshot {
            hkcu_app: Some("deny"),
            ..allow
        };
        assert_eq!(evaluate_consent(per_app), Err(ConsentDenial::AppConsent));
        let e = select_capture_backend_with_consent(
            CaptureMode::Fallback,
            Some(1),
            evaluate_consent(per_app),
            Ok(false),
            false,
        )
        .unwrap_err();
        assert!(e.contains("NonPackaged") && e.contains("ms-settings:"), "{e}");
    }

    #[test]
    fn capture_unavailable_and_runtime_errors_guide_0x80070005_without_leaking_fallback_to_private() {
        let capability_err = "Please check to see if the appropriate capability has been declared. (0x80070005)";
        let why = capture_unavailable(Some(1), Err(capability_err.into())).unwrap();
        assert!(why.contains("0x80070005"), "{why}");
        assert!(why.contains("ms-settings:privacy-graphicscaptureprogrammatic"), "{why}");
        assert!(why.contains("AppPrivacy"), "{why}");
        assert!(why.contains("--capture=fallback"), "{why}");

        // Localized Windows error strings still match via the hex HRESULT.
        let localized = capture_unavailable(Some(1), Err("拒绝访问。 (0x80070005)".into())).unwrap();
        assert!(
            localized.contains("ms-settings:privacy-graphicscaptureprogrammatic"),
            "{localized}"
        );

        // Private mode never suggests `--capture=fallback` and never duplicates the `capture: ` prefix.
        let priv_err =
            select_capture_backend_with_consent(CaptureMode::Wgc, Some(1), Ok(()), Err(capability_err.into()), true)
                .unwrap_err();
        assert!(priv_err.contains("Private mode"), "{priv_err}");
        assert!(priv_err.contains("0x80070005"), "{priv_err}");
        assert!(
            priv_err.contains("ms-settings:privacy-graphicscaptureprogrammatic"),
            "{priv_err}"
        );
        assert!(!priv_err.contains("--capture=fallback"), "{priv_err}");
        assert!(!priv_err.contains("(capture:"), "{priv_err}");

        // Runtime WGC E_ACCESSDENIED annotation is idempotent and respects Private mode.
        let rt_full = annotate_wgc_runtime_error("capture: monitor item: Access is denied. (0x80070005)".into(), false);
        assert!(rt_full.contains("--capture=fallback"), "{rt_full}");
        assert_eq!(annotate_wgc_runtime_error(rt_full.clone(), false), rt_full);

        let rt_priv = annotate_wgc_runtime_error("capture: window item: Access is denied. (0x80070005)".into(), true);
        assert!(
            rt_priv.contains("Private mode") && !rt_priv.contains("--capture=fallback"),
            "{rt_priv}"
        );

        let unrelated = "capture: Windows.Graphics.Capture sent no frame".to_string();
        assert_eq!(annotate_wgc_runtime_error(unrelated.clone(), false), unrelated);

        // WGC WinRT probe is skipped for Session 0, denied consent, and explicit DXGI/GDI.
        assert!(should_probe_wgc(CaptureMode::Wgc, Some(1), true));
        assert!(should_probe_wgc(CaptureMode::Fallback, Some(1), true));
        assert!(should_probe_wgc(CaptureMode::Wgc, None, true));
        assert!(!should_probe_wgc(CaptureMode::Wgc, Some(0), true));
        assert!(!should_probe_wgc(CaptureMode::Fallback, Some(0), true));
        assert!(!should_probe_wgc(CaptureMode::Wgc, Some(1), false));
        assert!(!should_probe_wgc(CaptureMode::Fallback, Some(1), false));
        assert!(!should_probe_wgc(CaptureMode::Dxgi, Some(1), true));
        assert!(!should_probe_wgc(CaptureMode::Gdi, Some(1), true));

        // Private + explicit DXGI/GDI always explains the flag conflict even when WGC wasn't probed.
        for mode in [CaptureMode::Dxgi, CaptureMode::Gdi] {
            let e = select_capture_backend_with_consent(mode, Some(1), Ok(()), Ok(false), true).unwrap_err();
            assert!(e.contains("--capture=dxgi/gdi is full screen only"), "{mode:?}: {e}");
        }
    }

    #[test]
    fn private_capture_skips_0x80070057_secondary_windows_only_when_main_window_captures() {
        let zh_err = "capture: window item: 参数错误。 (0x80070057)";
        let en_err = "capture: window item: The parameter is incorrect. (0x80070057)";
        let denied_err = "capture: window item: Access is denied. (0x80070005)";

        assert!(is_invalid_arg_error(zh_err));
        assert!(is_invalid_arg_error(en_err));
        assert!(!is_invalid_arg_error(denied_err));

        // Main window captured + uncapturable popup skipped -> succeeds.
        assert_eq!(private_capture_error(1, 1, Some(zh_err.into())), Ok(()));

        // Every window failed with 0x80070057 -> fails closed with the real error.
        assert_eq!(
            private_capture_error(0, 1, Some(zh_err.into())),
            Err(zh_err.to_string())
        );

        // No windows captured and no invalid-arg skips -> standard no-window error.
        assert_eq!(
            private_capture_error(0, 0, None),
            Err("capture: no window of the target app on screen".to_string())
        );
    }

    #[test]
    fn fitted_size_and_scaled_mask_protect_passwords_conservatively() {
        assert_eq!(fitted_size(3840, 2160, MAX_EDGE), (1920, 1080));
        assert_eq!(fitted_size(2560, 1440, MAX_EDGE), (1920, 1080));
        assert_eq!(fitted_size(1920, 1080, MAX_EDGE), (1920, 1080));
        assert_eq!(fitted_size(2160, 3840, MAX_EDGE), (1080, 1920));

        // 4K monitor GPU-downscaled 2x to 1920x1080: password field at global [200, 100, 100, 40].
        let mut white = Bgra {
            width: 1920,
            height: 1080,
            data: vec![255u8; 1920 * 1080 * 4],
        };
        let region = [0.0, 0.0, 3840.0, 2160.0];
        let cropped = crop_scaled(&white, [0.0, 0.0], [3840, 2160], region).unwrap();
        assert_eq!((cropped.width, cropped.height), (1920, 1080));
        mask_scaled(&mut white, region, &[[200.0, 100.0, 100.0, 40.0]]);
        // Scaled center (125, 60) and edges (100, 50) & (150, 70) must all be masked pure black.
        for (px_x, px_y) in [(100, 50), (125, 60), (150, 70)] {
            let p = white.px(px_x, px_y);
            assert_eq!(p, &[0, 0, 0, 255], "pixel ({px_x},{px_y}) must stay masked");
        }
        // Far outside remains white.
        assert_eq!(white.px(500, 500), &[255, 255, 255, 255]);
    }
}
