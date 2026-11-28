#[cfg(windows)]
use anyhow::{Context, Result};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, DestroyIcon, GetSystemMetrics, HICON, LR_DEFAULTCOLOR, SM_CXICON,
    SM_CXSMICON,
};

/// Icon version required by `CreateIconFromResourceEx` (0x00030000).
#[cfg(windows)]
const ICON_RESOURCE_VERSION: u32 = 0x0003_0000;

/// Relative heights of the five vertical soundwave bars.
const BAR_HEIGHTS: [f32; 5] = [0.24, 0.48, 0.66, 0.42, 0.22];

/// Visual state of the Soundwave application icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IconState {
    Enabled,
    Disabled,
}

impl IconState {
    pub(crate) const fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// Renders the Soundwave icon for the given audio state into an RGBA8 buffer of
/// `size * size * 4` bytes using 4x4 supersampling anti-aliasing.
pub(crate) fn render_rgba(size: u32, state: IconState) -> Vec<u8> {
    let size = size.max(1);
    let mut pixels = vec![0_u8; (size * size * 4) as usize];
    let inv_size = 1.0 / (size as f32);
    const SUBSAMPLES: u32 = 4;
    const INV_SUBSAMPLES: f32 = 1.0 / (SUBSAMPLES as f32);
    const SAMPLE_WEIGHT: f32 = 1.0 / ((SUBSAMPLES * SUBSAMPLES) as f32);

    for y in 0..size {
        for x in 0..size {
            let mut r_sum = 0.0_f32;
            let mut g_sum = 0.0_f32;
            let mut b_sum = 0.0_f32;
            let mut a_sum = 0.0_f32;

            for sy in 0..SUBSAMPLES {
                let py = ((y as f32) + ((sy as f32) + 0.5) * INV_SUBSAMPLES) * inv_size;
                for sx in 0..SUBSAMPLES {
                    let px = ((x as f32) + ((sx as f32) + 0.5) * INV_SUBSAMPLES) * inv_size;
                    let [r, g, b, a] = sample_icon(px, py, state);
                    r_sum += r * a;
                    g_sum += g * a;
                    b_sum += b * a;
                    a_sum += a;
                }
            }

            let alpha = (a_sum * SAMPLE_WEIGHT).clamp(0.0, 1.0);
            let idx = ((y * size + x) * 4) as usize;
            if alpha > 0.0 {
                let inv_a = SAMPLE_WEIGHT / alpha;
                pixels[idx] = to_u8(r_sum * inv_a);
                pixels[idx + 1] = to_u8(g_sum * inv_a);
                pixels[idx + 2] = to_u8(b_sum * inv_a);
                pixels[idx + 3] = to_u8(alpha);
            }
        }
    }

    pixels
}

/// Evaluates the Soundwave icon color (straight RGBA in `[0.0, 1.0]`) at
/// normalized coordinates `(u, v)` in `[0.0, 1.0]`.
fn sample_icon(u: f32, v: f32, state: IconState) -> [f32; 4] {
    // Rounded-square badge centered at (0.5, 0.5).
    let dx = (u - 0.5).abs();
    let dy = (v - 0.5).abs();
    let half_extent = 0.45;
    let corner_radius = 0.22;
    let badge_sdf = rounded_box_sdf(dx, dy, half_extent, half_extent, corner_radius);

    if badge_sdf > 0.0 {
        return [0.0, 0.0, 0.0, 0.0];
    }

    let t = (0.65 * u + 0.35 * v).clamp(0.0, 1.0);
    let (mut r, mut g, mut b) = match state {
        // Vivid blue diagonal gradient when audio transmission is enabled.
        IconState::Enabled => (
            lerp(0.09, 0.22, t),
            lerp(0.35, 0.72, t),
            lerp(0.76, 0.98, t),
        ),
        // Muted slate-gray gradient when audio transmission is paused/disabled.
        IconState::Disabled => (
            lerp(0.30, 0.20, t),
            lerp(0.33, 0.23, t),
            lerp(0.38, 0.27, t),
        ),
    };

    // Subtle inner rim for crisp separation on both dark and light taskbars.
    if -badge_sdf < 0.035 {
        match state {
            IconState::Enabled => {
                r = lerp(r, 0.85, 0.22);
                g = lerp(g, 0.94, 0.22);
                b = lerp(b, 1.0, 0.22);
            }
            IconState::Disabled => {
                r = lerp(r, 0.75, 0.18);
                g = lerp(g, 0.78, 0.18);
                b = lerp(b, 0.84, 0.18);
            }
        }
    }

    // In disabled state, draw a diagonal muted slash across the badge with a
    // dark background halo so it stays legible even at 16x16 tray size.
    if state == IconState::Disabled {
        let slash_dist = segment_distance(u, v, 0.22, 0.22, 0.78, 0.78);
        if slash_dist <= 0.052 {
            return [0.94, 0.31, 0.31, 1.0];
        }
        if slash_dist <= 0.088 {
            return [r, g, b, 1.0];
        }
    }

    // Five rounded vertical soundwave bars.
    let bar_spacing = 0.145;
    let bar_half_width = 0.044;
    let bar_radius = bar_half_width;
    for (index, &height) in BAR_HEIGHTS.iter().enumerate() {
        let center_x = 0.5 + (index as f32 - 2.0) * bar_spacing;
        let bar_sdf = rounded_box_sdf(
            (u - center_x).abs(),
            (v - 0.5).abs(),
            bar_half_width,
            height * 0.5,
            bar_radius,
        );
        if bar_sdf <= 0.0 {
            return match state {
                IconState::Enabled => [1.0, 1.0, 1.0, 1.0],
                IconState::Disabled => [0.68, 0.72, 0.78, 1.0],
            };
        }
    }

    [r, g, b, 1.0]
}

fn segment_distance(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let abx = bx - ax;
    let aby = by - ay;
    let apx = px - ax;
    let apy = py - ay;
    let denom = abx * abx + aby * aby;
    let t = if denom > 0.0 {
        ((apx * abx + apy * aby) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (ax + abx * t)).hypot(py - (ay + aby * t))
}

fn rounded_box_sdf(abs_x: f32, abs_y: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let qx = abs_x - (half_w - radius);
    let qy = abs_y - (half_h - radius);
    let outside = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Encodes a square RGBA8 image as a Win32 32-bpp DIB icon resource suitable for
/// `CreateIconFromResourceEx` (`BITMAPINFOHEADER` + bottom-up BGRA XOR mask +
/// 1-bpp AND mask).
pub(crate) fn encode_dib_icon(size: u32, rgba: &[u8]) -> Vec<u8> {
    let size = size.max(1);
    debug_assert_eq!(rgba.len(), (size * size * 4) as usize);

    let xor_bytes = (size * size * 4) as usize;
    let and_stride = (size.div_ceil(32) * 4) as usize;
    let and_bytes = and_stride * (size as usize);
    let mut dib = Vec::with_capacity(40 + xor_bytes + and_bytes);

    // BITMAPINFOHEADER (40 bytes, little-endian).
    dib.extend_from_slice(&40_u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    dib.extend_from_slice(&1_u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32_u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0_u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&((xor_bytes + and_bytes) as u32).to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0_i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0_i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0_u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0_u32.to_le_bytes()); // biClrImportant

    // Bottom-up BGRA pixels.
    for y in (0..size).rev() {
        let row_start = (y * size * 4) as usize;
        for x in 0..size {
            let i = row_start + (x * 4) as usize;
            dib.push(rgba[i + 2]); // B
            dib.push(rgba[i + 1]); // G
            dib.push(rgba[i]); // R
            dib.push(rgba[i + 3]); // A
        }
    }

    // 1-bpp AND mask (all zeroes: transparency comes from the 32-bit alpha channel).
    dib.resize(dib.len() + and_bytes, 0);
    dib
}

#[cfg(windows)]
pub(crate) struct AppIcon {
    handle: HICON,
}

#[cfg(windows)]
impl AppIcon {
    fn create(size: u32, state: IconState) -> Result<Self> {
        let rgba = render_rgba(size, state);
        let dib = encode_dib_icon(size, &rgba);
        let dim = i32::try_from(size).context("图标尺寸超出范围")?;
        let handle = unsafe {
            CreateIconFromResourceEx(&dib, true, ICON_RESOURCE_VERSION, dim, dim, LR_DEFAULTCOLOR)
        }
        .context("无法创建任务栏图标")?;
        Ok(Self { handle })
    }

    pub(crate) const fn handle(&self) -> HICON {
        self.handle
    }
}

#[cfg(windows)]
impl Drop for AppIcon {
    fn drop(&mut self) {
        let _ = unsafe { DestroyIcon(self.handle) };
    }
}

/// Owned small (title bar / tray) and large (taskbar / Alt-Tab) icons for one
/// audio transmission state.
#[cfg(windows)]
pub(crate) struct IconPair {
    small: AppIcon,
    large: AppIcon,
}

#[cfg(windows)]
impl IconPair {
    fn create(small_size: u32, large_size: u32, state: IconState) -> Result<Self> {
        Ok(Self {
            small: AppIcon::create(small_size, state)?,
            large: AppIcon::create(large_size, state)?,
        })
    }

    pub(crate) const fn small(&self) -> HICON {
        self.small.handle()
    }

    pub(crate) const fn large(&self) -> HICON {
        self.large.handle()
    }
}

/// Owned enabled and disabled Windows icon sets for the taskbar and tray.
#[cfg(windows)]
pub(crate) struct AppIcons {
    enabled: IconPair,
    disabled: IconPair,
}

#[cfg(windows)]
impl AppIcons {
    pub(crate) fn new() -> Result<Self> {
        let small_size = metric_icon_size(SM_CXSMICON, 16);
        let large_size = metric_icon_size(SM_CXICON, 32);
        Ok(Self {
            enabled: IconPair::create(small_size, large_size, IconState::Enabled)?,
            disabled: IconPair::create(small_size, large_size, IconState::Disabled)?,
        })
    }

    pub(crate) const fn for_enabled(&self, enabled: bool) -> &IconPair {
        match IconState::from_enabled(enabled) {
            IconState::Enabled => &self.enabled,
            IconState::Disabled => &self.disabled,
        }
    }
}

#[cfg(windows)]
fn metric_icon_size(
    metric: windows::Win32::UI::WindowsAndMessaging::SYSTEM_METRICS_INDEX,
    min: u32,
) -> u32 {
    let raw = unsafe { GetSystemMetrics(metric) };
    u32::try_from(raw).unwrap_or(min).clamp(min, 256)
}

#[cfg(test)]
mod tests {
    use super::{IconState, encode_dib_icon, render_rgba};

    #[test]
    fn renders_expected_rgba_geometry_for_enabled_and_disabled() {
        for size in [16_u32, 32, 48, 64] {
            let enabled = render_rgba(size, IconState::Enabled);
            let disabled = render_rgba(size, IconState::Disabled);
            assert_eq!(enabled.len(), (size * size * 4) as usize);
            assert_eq!(disabled.len(), (size * size * 4) as usize);
            assert_ne!(
                enabled, disabled,
                "enabled and disabled icons must be visually distinct"
            );

            // Outer corners are transparent due to the rounded badge.
            assert_eq!(enabled[3], 0, "top-left corner should be transparent");
            assert_eq!(disabled[3], 0, "top-left corner should be transparent");

            // Center pixel on the enabled icon is bright white from the middle bar.
            let mid = size / 2;
            let center = ((mid * size + mid) * 4) as usize;
            assert_eq!(enabled[center + 3], 255);
            assert!(
                enabled[center] > 160 && enabled[center + 1] > 200 && enabled[center + 2] > 235,
                "expected bright center soundwave bar pixel at size {size}, got {:?}",
                &enabled[center..center + 4]
            );

            // Center pixel on the disabled icon sits on the red diagonal mute slash.
            assert_eq!(disabled[center + 3], 255);
            assert!(
                disabled[center] > disabled[center + 1] && disabled[center] > disabled[center + 2],
                "expected red-tinted center slash pixel on disabled icon at size {size}, got {:?}",
                &disabled[center..center + 4]
            );
        }
    }

    #[test]
    fn encodes_valid_dib_icon_resource() {
        let size = 32_u32;
        let rgba = render_rgba(size, IconState::Enabled);
        let dib = encode_dib_icon(size, &rgba);

        let expected_xor = (size * size * 4) as usize;
        let expected_and = (size.div_ceil(32) * 4 * size) as usize;
        assert_eq!(dib.len(), 40 + expected_xor + expected_and);

        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 32);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 64);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
    }
}
