//! Builds the program's icon, version and manifest resources without any external tool.
//! The icon is drawn here; the linker takes the finished .res file.

use std::path::Path;

/// Colour of a point of the icon, x and y from 0 to 1, as red, green, blue, alpha.
fn icon(x: f32, y: f32) -> [f32; 4] {
    // Rounded square.
    let r = 0.2;
    let (dx, dy) = ((x - 0.5).abs() - (0.5 - r), (y - 0.5).abs() - (0.5 - r));
    if dx.max(0.0).hypot(dy.max(0.0)) > r {
        return [0.0; 4];
    }
    // A stack of discs: a full ellipse on top, arcs below.
    let ring = |cy: f32| {
        let (rx, ry) = (0.29, 0.115);
        let d = ((x - 0.5) / rx).hypot((y - cy) / ry);
        // Distance to the curve, corrected for its slope.
        let g = ((x - 0.5) / (rx * rx)).hypot((y - cy) / (ry * ry)) / d.max(1e-4);
        ((d - 1.0) / g.max(1e-4)).abs() < 0.034
    };
    let side = ((x - 0.5).abs() - 0.29).abs() < 0.034 && y > 0.285 && y < 0.715;
    let white = ring(0.285) || (y > 0.43 && ring(0.43)) || (y > 0.572 && ring(0.572)) || (y > 0.715 && ring(0.715)) || side;
    if white {
        [1.0, 1.0, 1.0, 1.0]
    } else {
        [0.13 - 0.05 * y, 0.47 - 0.16 * y, 0.76 - 0.2 * y, 1.0]
    }
}

/// One size as a device independent bitmap, bottom row first, followed by an empty mask.
fn image(n: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for x in [40u32, n as u32, 2 * n as u32, 1 | 32 << 16, 0, (n * n * 4) as u32, 0, 0, 0, 0] {
        v.extend(x.to_le_bytes());
    }
    const S: usize = 8;
    for y in (0..n).rev() {
        for x in 0..n {
            let mut sum = [0f32; 4];
            for k in 0..S * S {
                let at = |p: usize, s: usize| (p as f32 + (s as f32 + 0.5) / S as f32) / n as f32;
                let c = icon(at(x, k % S), at(y, k / S));
                (0..3).for_each(|i| sum[i] += c[i] * c[3]);
                sum[3] += c[3];
            }
            let byte = |i: usize| (sum[i] / sum[3].max(1e-6) * 255.0).round().clamp(0.0, 255.0) as u8;
            v.extend([byte(2), byte(1), byte(0), (sum[3] / (S * S) as f32 * 255.0).round() as u8]);
        }
    }
    v.resize(v.len() + n.div_ceil(32) * 4 * n, 0);
    v
}

fn resource(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for x in [0xFFFF, kind, 0xFFFF, id, 0, 0, 0x1030, 0x409, 0, 0, 0, 0] {
        out.extend(x.to_le_bytes());
    }
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// A node of the version resource: length, value length, type, key, value, children.
fn node(key: &str, text: bool, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let mut v = vec![0u8; 4];
    v.extend((text as u16).to_le_bytes());
    key.encode_utf16().chain([0]).for_each(|c| v.extend(c.to_le_bytes()));
    v.resize(v.len().next_multiple_of(4), 0);
    v.extend(value);
    for c in children {
        v.resize(v.len().next_multiple_of(4), 0);
        v.extend(c);
    }
    let n = if text { value.len() / 2 } else { value.len() } as u16;
    let len = v.len() as u16;
    v[0..2].copy_from_slice(&len.to_le_bytes());
    v[2..4].copy_from_slice(&n.to_le_bytes());
    v
}

fn version() -> Vec<u8> {
    let part = |k: &str| std::env::var(format!("CARGO_PKG_VERSION_{k}")).unwrap().parse::<u32>().unwrap();
    let (hi, lo) = (part("MAJOR") << 16 | part("MINOR"), part("PATCH") << 16);
    let fixed: Vec<u8> = [0xFEEF_04BDu32, 0x1_0000, hi, lo, hi, lo, 0x3F, 0, 0x4_0004, 1, 0, 0, 0].iter().flat_map(|x| x.to_le_bytes()).collect();
    let s = |k: &str, t: &str| node(k, true, &t.encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect::<Vec<_>>(), &[]);
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let table = node("040904B0", true, &[], &[s("FileDescription", "DataArc"), s("ProductName", "DataArc"), s("FileVersion", &ver), s("ProductVersion", &ver), s("OriginalFilename", "dataarc.exe")]);
    let var = node("VarFileInfo", true, &[], &[node("Translation", false, &[0x09, 0x04, 0xB0, 0x04], &[])]);
    node("VS_VERSION_INFO", false, &fixed, &[node("StringFileInfo", true, &[], &[table]), var])
}

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
<dependency><dependentAssembly><assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/></dependentAssembly></dependency>
<application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings><dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness></windowsSettings></application>
</assembly>"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    // A resource file starts with an empty entry.
    let mut out = vec![0, 0, 0, 0, 32, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0];
    out.resize(32, 0);
    let sizes = [16, 20, 24, 32, 40, 48, 64, 256];
    let mut group = vec![0, 0, 1, 0, sizes.len() as u8, 0];
    for (i, &n) in sizes.iter().enumerate() {
        let img = image(n);
        group.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        group.extend((img.len() as u32).to_le_bytes());
        group.extend((i as u16 + 1).to_le_bytes());
        resource(&mut out, 3, i as u16 + 1, &img);
    }
    resource(&mut out, 14, 1, &group);
    resource(&mut out, 16, 1, &version());
    resource(&mut out, 24, 1, MANIFEST.as_bytes());
    let file = Path::new(&std::env::var("OUT_DIR").unwrap()).join("dataarc.res");
    std::fs::write(&file, out).unwrap();
    println!("cargo:rustc-link-arg-bin=dataarc={}", file.display());
}
