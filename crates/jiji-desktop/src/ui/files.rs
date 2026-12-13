//! A file's icon: its kind as a glyph, its language as a hue.

use gpui::{div, prelude::*, App, Div, Svg};

use super::icon::{icon, IconName};
use crate::theme::{theme, FileHue, Theme};
use jiji_core::snapshot::FileStatus;

pub fn status_glyph(status: FileStatus, theme: &Theme) -> (&'static str, gpui::Hsla) {
    match status {
        FileStatus::Added => ("A", theme.add_fg),
        // The usual case stays quiet; color marks the files that came or
        // went.
        FileStatus::Modified => ("M", theme.text3),
        FileStatus::Removed => ("D", theme.del_fg),
        FileStatus::Renamed => ("R", theme.accent_strong),
        FileStatus::Copied => ("C", theme.accent_strong),
    }
}

/// The glyph and hue for a file, by its name.
pub fn file_glyph(name: &str) -> (IconName, FileHue) {
    let name = name.rsplit('/').next().unwrap_or(name);
    let lower = name.to_ascii_lowercase();
    // Whole names first: the files a repository is known by.
    match lower.as_str() {
        "cargo.lock" | "bun.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml"
        | "bun.lockb" | "flake.lock" | "go.sum" => return (IconName::FileLock, FileHue::Muted),
        "makefile" | "justfile" | "dockerfile" => return (IconName::FileTerminal, FileHue::Shell),
        "license" | "licence" | "copying" => return (IconName::FileText, FileHue::Muted),
        _ => {}
    }
    let ext = lower.rsplit_once('.').map_or("", |(_, ext)| ext);
    match ext {
        "rs" => (IconName::FileCode, FileHue::Rust),
        "ts" | "tsx" | "mts" | "cts" => (IconName::FileCode, FileHue::TypeScript),
        "js" | "jsx" | "mjs" | "cjs" => (IconName::FileCode, FileHue::JavaScript),
        "svelte" | "vue" | "astro" => (IconName::FileCode, FileHue::Svelte),
        "html" | "htm" | "xml" | "svg" => (IconName::FileCode, FileHue::Markup),
        "css" | "scss" | "sass" | "less" => (IconName::FileCode, FileHue::Style),
        "json" | "jsonc" | "json5" => (IconName::FileJson, FileHue::Data),
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "env" | "editorconfig" => {
            (IconName::FileSliders, FileHue::Config)
        }
        "md" | "mdx" | "markdown" | "txt" | "rst" | "adoc" => (IconName::FileText, FileHue::Docs),
        "py" | "pyi" => (IconName::FileCode, FileHue::Python),
        "go" => (IconName::FileCode, FileHue::Go),
        "sh" | "bash" | "zsh" | "fish" | "nu" => (IconName::FileTerminal, FileHue::Shell),
        "c" | "h" | "cc" | "cpp" | "hpp" | "cxx" | "m" | "mm" | "swift" | "zig" | "java" | "kt"
        | "kts" | "rb" | "ex" | "exs" | "hs" | "ml" | "lua" => {
            (IconName::FileCode, FileHue::Native)
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "ico" | "icns" | "bmp" | "tif" | "tiff"
        | "avif" | "heic" | "heif" => (IconName::FileImage, FileHue::Image),
        "lock" => (IconName::FileLock, FileHue::Muted),
        _ => (IconName::File, FileHue::Muted),
    }
}

/// When only the beginning fits, keep the extension visible. Dotfiles
/// and long suffixes still shrink as a single name.
pub fn file_name(name: &str) -> Div {
    let (stem, suffix) = crate::logic::text::file_name_parts(name);
    super::h_flex()
        .min_w_0()
        .child(div().min_w_0().child(super::truncated(stem.to_owned())))
        .when(!suffix.is_empty(), |el| {
            el.child(div().flex_shrink_0().child(suffix.to_owned()))
        })
}

/// A file's icon at `size`, in its language's hue.
pub fn file_icon(name: &str, size: f32, cx: &App) -> Svg {
    let (glyph, hue) = file_glyph(name);
    icon(glyph, size, theme(cx).file_hue(hue))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_known_by_name_then_extension() {
        assert_eq!(
            file_glyph("src/main.rs"),
            (IconName::FileCode, FileHue::Rust)
        );
        assert_eq!(
            file_glyph("Cargo.lock"),
            (IconName::FileLock, FileHue::Muted)
        );
        assert_eq!(file_glyph("README.md").1, FileHue::Docs);
        assert_eq!(file_glyph("tokens.CSS").1, FileHue::Style);
        assert_eq!(file_glyph("Makefile").1, FileHue::Shell);
        assert_eq!(file_glyph("notes"), (IconName::File, FileHue::Muted));
    }
}
