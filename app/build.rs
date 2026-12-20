use std::fs;
use std::path::Path;

fn render_svg(svg_path: &Path, out_path: &Path, size: u32) {
    let data = fs::read(svg_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", svg_path.display()));
    let opt = resvg::usvg::Options {
        // Use the same palette for native SVG artwork and the web views.
        style_sheet: Some(include_str!("../design/theme.css").to_owned()),
        ..Default::default()
    };
    let tree = resvg::usvg::Tree::from_data(&data, &opt)
        .unwrap_or_else(|e| panic!("failed to parse SVG {}: {e}", svg_path.display()));

    let mut pixmap = resvg::tiny_skia::Pixmap::new(size, size)
        .expect("failed to allocate icon pixmap");
    let tree_size = tree.size();
    let sx = size as f32 / tree_size.width();
    let sy = size as f32 / tree_size.height();
    let transform = resvg::tiny_skia::Transform::from_scale(sx, sy);

    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let png = pixmap
        .encode_png()
        .unwrap_or_else(|e| panic!("failed to encode PNG {}: {e}", out_path.display()));
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).expect("failed to create icon output directory");
    }
    fs::write(out_path, png)
        .unwrap_or_else(|e| panic!("failed to write {}: {e}", out_path.display()));
}

fn main() {
    println!("cargo:rerun-if-changed=../design/theme.css");
    println!("cargo:rerun-if-changed=icons/seadive.svg");
    println!("cargo:rerun-if-changed=icons/tray.svg");
    println!("cargo:rerun-if-changed=icons/tray-active.svg");

    // Copy single source of truth theme into static UI folder (gitignored).
    fs::create_dir_all("ui").expect("failed to create ui directory");
    fs::copy("../design/theme.css", "ui/theme.css")
        .expect("failed to copy ../design/theme.css to ui/theme.css");

    // Render original SVG icons into PNG sizes required by Tauri and tray.
    let app_svg = Path::new("icons/seadive.svg");
    render_svg(app_svg, Path::new("icons/32x32.png"), 32);
    render_svg(app_svg, Path::new("icons/128x128.png"), 128);
    render_svg(app_svg, Path::new("icons/128x128@2x.png"), 256);
    render_svg(app_svg, Path::new("icons/icon.png"), 512);
    fs::copy("icons/128x128@2x.png", "ui/setup-icon.png").expect("copy setup icon");

    render_svg(Path::new("icons/tray.svg"), Path::new("icons/tray.png"), 44);
    render_svg(
        Path::new("icons/tray-active.svg"),
        Path::new("icons/tray-active.png"),
        44,
    );

    tauri_build::build();
}
