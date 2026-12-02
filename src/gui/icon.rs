//! The application icon, rendered in code (anti-aliased) so no resource compiler is needed
//! at runtime. `build.rs` embeds the same artwork into the .exe.

use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

/// Coverage-based renderer: returns premultiplied BGRA pixels (top-down).
pub fn render(size: u32) -> Vec<u32> {
    let s = size as f32;
    let mut px = vec![0u32; (size * size) as usize];
    let ss = 4;
    for y in 0..size {
        for x in 0..size {
            let (mut bg, mut fg) = (0.0f32, 0.0f32);
            for sy in 0..ss {
                for sx in 0..ss {
                    let fx = (x as f32 + (sx as f32 + 0.5) / ss as f32) / s;
                    let fy = (y as f32 + (sy as f32 + 0.5) / ss as f32) / s;
                    // rounded square
                    let r = 0.22;
                    let qx = (fx - 0.5).abs() - (0.5 - r);
                    let qy = (fy - 0.5).abs() - (0.5 - r);
                    let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                    let inside_bg = d <= 0.0;
                    // ring
                    let dc = ((fx - 0.43).powi(2) + (fy - 0.43).powi(2)).sqrt();
                    let ring = (dc - 0.215).abs() <= 0.06;
                    // handle (segment with round caps)
                    let (ax, ay, bx, by) = (0.60, 0.60, 0.78, 0.78);
                    let (vx, vy) = (bx - ax, by - ay);
                    let t = (((fx - ax) * vx + (fy - ay) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
                    let dl = ((fx - ax - t * vx).powi(2) + (fy - ay - t * vy).powi(2)).sqrt();
                    let handle = dl <= 0.075;
                    if inside_bg {
                        bg += 1.0;
                        if ring || handle {
                            fg += 1.0;
                        }
                    }
                }
            }
            let n = (ss * ss) as f32;
            let a = bg / n;
            // fraction of the covered area that is white (straight, non-premultiplied alpha)
            let w = if bg > 0.0 { fg / bg } else { 0.0 };
            let mix = |c: f32| (c * (1.0 - w) + 255.0 * w).round() as u32;
            let (r, g, b) = (mix(0x25 as f32), mix(0x63 as f32), mix(0xEB as f32));
            let al = (a * 255.0).round() as u32;
            px[(y * size + x) as usize] = (al << 24) | (r << 16) | (g << 8) | b;
        }
    }
    px
}

pub fn make_icon(size: u32) -> HICON {
    unsafe {
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size as i32,
            biHeight: -(size as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(std::ptr::null_mut(), &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color.is_null() || bits.is_null() {
            return std::ptr::null_mut();
        }
        let px = render(size);
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        let mask_bytes = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
        let mask = CreateBitmap(size as i32, size as i32, 1, 1, mask_bytes.as_ptr() as *const _);
        let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}
