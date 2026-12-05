//! Native unit tests for folder import filtering, relative path parsing, and sorting.

#[path = "../../src/folder_import.rs"]
mod policy;

use policy::{FolderEntry, filter_and_sort_entries, is_ignored_segment, is_importable_folder_file, parse_webkit_relative_dirs};

#[test]
fn ignores_os_junk_hidden_files_and_non_media_extensions() {
    assert!(is_ignored_segment(".DS_Store"));
    assert!(is_ignored_segment(".git"));
    assert!(is_ignored_segment("Thumbs.db"));
    assert!(is_ignored_segment("desktop.ini"));
    assert!(is_ignored_segment("__MACOSX"));
    assert!(!is_ignored_segment("镜头A"));

    assert!(is_importable_folder_file("clip01.MP4"));
    assert!(is_importable_folder_file("bgm.mp3"));
    assert!(is_importable_folder_file("cover.png"));
    assert!(is_importable_folder_file("subs.srt"));
    assert!(!is_importable_folder_file("readme.txt"));
    assert!(!is_importable_folder_file("backup.fcproj"));
    assert!(!is_importable_folder_file(".hidden.mp4"));
}

#[test]
fn parses_webkit_relative_paths_across_separators_and_unicode() {
    assert_eq!(parse_webkit_relative_dirs("素材包/A镜头/01.mp4"), vec!["素材包", "A镜头"]);
    assert_eq!(parse_webkit_relative_dirs(r"Footage\Sub\clip.mov"), vec!["Footage", "Sub"]);
    assert_eq!(parse_webkit_relative_dirs("clip.mp4"), Vec::<String>::new());
}

#[test]
fn filters_hidden_subtrees_and_sorts_deterministically() {
    let entries = vec![
        FolderEntry { dirs: vec!["素材包".into(), "B镜头".into()], name: "02.mp4".into(), payload: 1 },
        FolderEntry { dirs: vec!["素材包".into(), "__MACOSX".into()], name: "ghost.mp4".into(), payload: 2 },
        FolderEntry { dirs: vec!["素材包".into(), ".hidden".into()], name: "secret.mp4".into(), payload: 3 },
        FolderEntry { dirs: vec!["素材包".into()], name: "notes.txt".into(), payload: 4 },
        FolderEntry { dirs: vec!["素材包".into()], name: "project.fcproj".into(), payload: 5 },
        FolderEntry { dirs: vec!["素材包".into(), "A镜头".into()], name: "10.mp4".into(), payload: 6 },
        FolderEntry { dirs: vec!["素材包".into(), "A镜头".into()], name: "01.mp4".into(), payload: 7 },
        FolderEntry { dirs: vec!["素材包".into()], name: "bgm.wav".into(), payload: 8 },
    ];
    let sorted = filter_and_sort_entries(entries);
    let summary: Vec<(Vec<String>, String)> = sorted.into_iter().map(|e| (e.dirs, e.name)).collect();
    assert_eq!(
        summary,
        vec![
            (vec!["素材包".into()], "bgm.wav".into()),
            (vec!["素材包".into(), "A镜头".into()], "01.mp4".into()),
            (vec!["素材包".into(), "A镜头".into()], "10.mp4".into()),
            (vec!["素材包".into(), "B镜头".into()], "02.mp4".into()),
        ]
    );
}
