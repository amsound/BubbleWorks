//! Compiles the Slint interface, and renders the window icon from the vector logo at
//! build time, so the SVG in `assets/` is the only source. For
//! Windows targets it also embeds the logo as the .exe's icon resource.

use std::path::{Path, PathBuf};
use std::process::Command;

use resvg::{tiny_skia, usvg};

fn render(tree: &usvg::Tree, n: u32) -> tiny_skia::Pixmap {
    let mut pixmap = tiny_skia::Pixmap::new(n, n).expect("pixmap");
    let scale = n as f32 / tree.size().width().max(tree.size().height());
    resvg::render(
        tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    pixmap
}

fn main() {
    // The standard widgets look native: cupertino on a Mac, fluent elsewhere.
    let style = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        "cupertino"
    } else {
        "fluent"
    };
    let config = slint_build::CompilerConfiguration::new().with_style(style.into());
    slint_build::compile_with_config("ui/main.slint", config).expect("Slint UI failed to compile");
    check_icon_colours(Path::new("ui/icons"));

    // The folder is read when the script runs, not baked in when it was compiled: a build
    // script compiled in another checkout of the code can otherwise point at that one.
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let svg = format!("{dir}/../../assets/logo.svg");
    println!("cargo:rerun-if-changed={svg}");
    println!("cargo:rerun-if-changed=build.rs");
    let data = std::fs::read(svg).expect("assets/logo.svg");
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default()).expect("valid SVG");
    let pixmap = render(&tree, 256);
    // tiny-skia stores premultiplied alpha; the window icon wants straight RGBA.
    let rgba: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(out.join("icon-256.rgba"), rgba).expect("write icon");
    // The same icon as a PNG, for native alerts (alerts.rs).
    std::fs::write(
        out.join("icon-256.png"),
        pixmap.encode_png().expect("encode icon"),
    )
    .expect("write icon");

    if std::env::var("TARGET")
        .unwrap_or_default()
        .contains("windows")
    {
        windows_icon(&tree, &out);
    }
}

/// Every icon SVG is drawn white (or with no fill): `SvgIcon` tints it to the theme's
/// colour, which only works from white. Fluent's own files come in #212121 and showed
/// near black (the Playout Log's Export icon, twice), so a file in any other colour
/// stops the build here and names the file to fix.
fn check_icon_colours(dir: &Path) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            check_icon_colours(&path);
            continue;
        }
        if path.extension().and_then(|x| x.to_str()) != Some("svg") {
            continue;
        }
        println!("cargo:rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("icon {}: {e}", path.display()))
            .replace('\'', "\"");
        // A shape with no colour at all draws black: some white must be named.
        let lower = text.to_ascii_lowercase();
        assert!(
            ["\"#fff\"", "\"#ffffff\"", "\"white\"", ":#fff", ":#ffffff", ":white"]
                .iter()
                .any(|w| lower.contains(w)),
            "icon {} names no white fill or stroke, so it draws black: add fill=\"#fff\"",
            path.display()
        );
        for key in [
            "fill=\"",
            "stroke=\"",
            "fill:",
            "stroke:",
            "stop-color=\"",
            "stop-color:",
        ] {
            for (at, _) in text.match_indices(key) {
                let rest = &text[at + key.len()..];
                let value: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| !matches!(c, '"' | ';' | '\'' | ' ' | '}'))
                    .collect();
                let ok = matches!(
                    value.to_ascii_lowercase().as_str(),
                    "#fff" | "#ffffff" | "white" | "none" | "transparent"
                ) || value.starts_with("url(");
                assert!(
                    ok,
                    "icon {} is drawn in {value}: icons must be white (#fff) so they \
                     take the theme's colour; change {key}{value} to #fff",
                    path.display()
                );
            }
        }
    }
}

/// The Windows application manifest:
/// - Common Controls 6, which has the native TaskDialog alerts (alerts.rs falls back to
///   the plain message box without it);
/// - Windows 10 and 11 as supported systems (otherwise Windows runs Bubble with the
///   behaviour kept for programs written for Vista);
/// - per-monitor DPI awareness v2 from the first moment, so every window is sharp at
///   any scale and on mixed-scale monitors (winit asks for the same at start-up);
/// - long paths, so a session or audio file deeper than 260 characters opens where
///   Windows allows long paths (a system setting).
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#;

/// Embeds `bubble.ico` (16–256 px, PNG entries) as the .exe icon. Cosmetic, so never
/// fatal: without a resource compiler the .exe builds with the default icon.
fn windows_icon(tree: &usvg::Tree, out: &Path) {
    let sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let pngs: Vec<Vec<u8>> = sizes
        .iter()
        .filter_map(|&n| render(tree, n).encode_png().ok())
        .collect();
    if pngs.len() != sizes.len() {
        println!("cargo:warning=icon: could not encode PNGs; building without an icon");
        return;
    }
    let mut ico = vec![0, 0, 1, 0];
    ico.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (n, png) in sizes.iter().zip(&pngs) {
        let side = if *n >= 256 { 0 } else { *n as u8 };
        ico.extend_from_slice(&[side, side, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes()); // planes
        ico.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for png in &pngs {
        ico.extend_from_slice(png);
    }
    // The .rc names the icon (and the manifest) by bare file names and is compiled in
    // OUT_DIR, which avoids escaping an absolute path inside the resource script. The
    // manifest asks for Common Controls 6, which has the native TaskDialog alerts
    // (alerts.rs falls back to the plain message box without it).
    if std::fs::write(out.join("bubble.ico"), &ico).is_err()
        || std::fs::write(out.join("bubble.manifest"), MANIFEST).is_err()
        || std::fs::write(
            out.join("icon.rc"),
            "1 ICON \"bubble.ico\"\n1 24 \"bubble.manifest\"\n",
        )
        .is_err()
    {
        println!("cargo:warning=icon: could not write the resource files");
        return;
    }
    let res = out.join("icon.res");
    let ok = |cmd: &str, args: &[&str]| {
        Command::new(cmd)
            .args(args)
            .current_dir(out)
            .status()
            .is_ok_and(|s| s.success())
    };
    let res_s = res.to_string_lossy().to_string();
    let obj = out.join("icon.o");
    let obj_s = obj.to_string_lossy().to_string();
    let linked = if (ok("zig", &["rc", "/fo", &res_s, "icon.rc"])
        || ok("llvm-rc", &["/fo", &res_s, "icon.rc"]))
        && res.exists()
    {
        Some(res)
    } else if ok("windres", &["icon.rc", "-O", "coff", "-o", &obj_s]) && obj.exists() {
        Some(obj)
    } else {
        None
    };
    match linked {
        Some(r) => println!("cargo:rustc-link-arg-bins={}", r.display()),
        None => println!(
            "cargo:warning=icon: no resource compiler (zig rc, llvm-rc, windres); \
             building without an icon"
        ),
    }
}
