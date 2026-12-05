//! Pure folder-import filtering, relative path parsing, and deterministic ordering.
//!
//! Kept target-independent so native host unit tests exercise the exact same
//! rules used by `import.rs` on `wasm32`.

const SUPPORTED_EXTENSIONS: &[&str] = &[
    // Video
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "mxf", "mts", "m2ts", "m2t", "ts", "mpg", "mpeg", "vob", "mod", "tod", "m2v", "m1v", "mpv", "3gp", "y4m", "apv",
    // Audio
    "wav", "wave", "bwf", "aif", "aiff", "mp3", "mp2", "m4a", "aac", "flac", "ogg", "opus", // Stills
    "png", "jpg", "jpeg", "gif", "webp", "tif", "tiff", "bmp", "tga", "dpx", "exr", "hdr", "dng", "psd",
    // Captions & interchange (explicitly excluding `.fcproj` so importing a folder never replaces the open project)
    "srt", "vtt", "scc", "edl", "xml", "fcpxml", "otio", "aaf", "omf", "prfpset",
];

/// One importable file discovered while scanning a folder, paired with its relative subfolder path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderEntry<T> {
    /// Subfolder segments starting from the chosen root folder name (e.g. `["Footage", "CamA"]`).
    pub dirs: Vec<String>,
    pub name: String,
    pub payload: T,
}

/// Returns `true` for OS metadata files/folders and hidden entries that should be skipped during folder import.
pub fn is_ignored_segment(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.eq_ignore_ascii_case("Thumbs.db")
        || trimmed.eq_ignore_ascii_case("desktop.ini")
        || trimmed.eq_ignore_ascii_case("__MACOSX")
}

/// Returns `true` when `name` is a non-hidden file with an extension supported for folder media import.
pub fn is_importable_folder_file(name: &str) -> bool {
    if is_ignored_segment(name) {
        return false;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    SUPPORTED_EXTENSIONS.iter().any(|allowed| allowed.eq_ignore_ascii_case(ext))
}

/// Extract relative directory segments from a browser `<input webkitdirectory>` `webkitRelativePath`
/// (e.g. `"Footage/CamA/clip01.mp4"` -> `["Footage", "CamA"]`).
pub fn parse_webkit_relative_dirs(rel_path: &str) -> Vec<String> {
    let parts: Vec<&str> = rel_path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 {
        return Vec::new();
    }
    parts[..parts.len() - 1].iter().map(|s| (*s).to_owned()).collect()
}

/// Filter out ignored directories/files and unsupported extensions, then sort deterministically
/// by folder hierarchy and filename (case-insensitive).
pub fn filter_and_sort_entries<T>(entries: Vec<FolderEntry<T>>) -> Vec<FolderEntry<T>> {
    let mut kept: Vec<FolderEntry<T>> =
        entries.into_iter().filter(|entry| !entry.dirs.iter().any(|seg| is_ignored_segment(seg)) && is_importable_folder_file(&entry.name)).collect();
    kept.sort_by(|a, b| {
        let dir_cmp = a.dirs.iter().map(|s| s.to_lowercase()).cmp(b.dirs.iter().map(|s| s.to_lowercase()));
        dir_cmp.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.name.cmp(&b.name))
    });
    kept
}
