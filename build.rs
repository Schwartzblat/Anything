//! Build script: writes a Windows .res file (icon group + application manifest) by hand and
//! hands it to the MSVC linker, so no resource compiler (rc.exe) is required.

use std::io::Write;

/// Same artwork as src/gui/icon.rs, straight (non-premultiplied) BGRA, top-down.
fn render(size: u32) -> Vec<u32> {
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
                    let r = 0.22;
                    let qx = (fx - 0.5).abs() - (0.5 - r);
                    let qy = (fy - 0.5).abs() - (0.5 - r);
                    let d = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                    let dc = ((fx - 0.43).powi(2) + (fy - 0.43).powi(2)).sqrt();
                    let ring = (dc - 0.215).abs() <= 0.06;
                    let (ax, ay, bx, by) = (0.60, 0.60, 0.78, 0.78);
                    let (vx, vy) = (bx - ax, by - ay);
                    let t = (((fx - ax) * vx + (fy - ay) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
                    let dl = ((fx - ax - t * vx).powi(2) + (fy - ay - t * vy).powi(2)).sqrt();
                    if d <= 0.0 {
                        bg += 1.0;
                        if ring || dl <= 0.075 {
                            fg += 1.0;
                        }
                    }
                }
            }
            let n = (ss * ss) as f32;
            let a = bg / n;
            let w = if bg > 0.0 { fg / bg } else { 0.0 };
            let mix = |c: f32| (c * (1.0 - w) + 255.0 * w).round() as u32;
            let al = (a * 255.0).round() as u32;
            px[(y * size + x) as usize] = (al << 24) | (mix(0x25 as f32) << 16) | (mix(0x63 as f32) << 8) | mix(0xEB as f32);
        }
    }
    px
}

fn icon_image(size: u32) -> Vec<u8> {
    let px = render(size);
    let mut out = Vec::new();
    // BITMAPINFOHEADER (height doubled: XOR + AND masks)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&((size * 2) as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mask_row = size.div_ceil(32) * 4;
    out.extend_from_slice(&(size * size * 4 + mask_row * size).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    for y in (0..size).rev() {
        for x in 0..size {
            out.extend_from_slice(&px[(y * size + x) as usize].to_le_bytes());
        }
    }
    out.extend(std::iter::repeat_n(0u8, (mask_row * size) as usize));
    out
}

fn entry(out: &mut Vec<u8>, ty: u16, name: u16, lang: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&ty.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0x1030u16.to_le_bytes());
    out.extend_from_slice(&lang.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Anything" version="0.1.0.0" processorArchitecture="amd64"/>
  <description>Anything</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security><requestedPrivileges><requestedExecutionLevel level="asInvoker" uiAccess="false"/></requestedPrivileges></security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application><supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/></application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <heapType xmlns="http://schemas.microsoft.com/SMI/2020/WindowsSettings">SegmentHeap</heapType>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows-msvc") {
        return;
    }
    let mut res = Vec::new();
    // Leading empty resource required by the .res format.
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 128];
    let mut group = Vec::new();
    group.extend_from_slice(&0u16.to_le_bytes());
    group.extend_from_slice(&1u16.to_le_bytes());
    group.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    for (i, &s) in sizes.iter().enumerate() {
        let img = icon_image(s);
        let id = (i + 1) as u16;
        entry(&mut res, 3, id, 0x0409, &img);
        group.push(s as u8);
        group.push(s as u8);
        group.push(0);
        group.push(0);
        group.extend_from_slice(&1u16.to_le_bytes());
        group.extend_from_slice(&32u16.to_le_bytes());
        group.extend_from_slice(&(img.len() as u32).to_le_bytes());
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, 14, 1, 0x0409, &group);
    entry(&mut res, 24, 1, 0x0409, MANIFEST.as_bytes());

    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("anything.res");
    std::fs::File::create(&out).unwrap().write_all(&res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
    // Resolve the programs' own DLL imports from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32),
    // never from the folder the program runs from: Setup, a portable copy elevated from
    // Downloads, and the uninstaller's temporary copy all run with administrator rights.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
}
