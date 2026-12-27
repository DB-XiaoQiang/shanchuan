use std::fs;
use std::path::Path;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

/// Loads a system CJK font so Simplified Chinese renders crisply without bundling
/// multi-megabyte font files into the executable.
pub fn configure_fonts(ctx: &egui::Context) {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\msyh.ttf",
            r"C:\Windows\Fonts\msyhbd.ttc",
            r"C:\Windows\Fonts\simhei.ttf",
            r"C:\Windows\Fonts\simsun.ttc",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/STHeiti Light.ttc",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        ]
    };

    let mut fonts = FontDefinitions::default();
    for path in candidates {
        if Path::new(path).exists() {
            if let Ok(bytes) = fs::read(path) {
                fonts
                    .font_data
                    .insert("cjk_system".to_owned(), FontData::from_owned(bytes).into());
                if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
                    prop.insert(0, "cjk_system".to_owned());
                }
                if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
                    mono.push("cjk_system".to_owned());
                }
                break;
            }
        }
    }
    ctx.set_fonts(fonts);
}
