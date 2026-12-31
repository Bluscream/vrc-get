/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_zip::base::read1::seek::ZipArchiveReader;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, DeflateOption, ZipEntryBuilder};
use tokio_util::compat::TokioAsyncReadCompatExt;
use vrc_get_vpm::backup::{
    BackupFormat, BackupOptions, create_backup, extract_backup, is_backup_archive,
    read_backup_metadata,
};

const METADATA_JSON: &str = r#"{
  "version": 1,
  "created_at": 1767100000,
  "created_at_iso": "2025-12-30T13:06:40+00:00",
  "alcom_version": "1.1.9-beta.0",
  "project_name": "Avatar",
  "project_path": "C:\\Projects\\Avatar",
  "backup_path": "D:\\Backups\\Avatar.zip",
  "unity_version": "2022.3.22f1",
  "vpm_dependencies": { "com.vrchat.base": "3.7.0" },
  "installed_packages": [{ "name": "com.vrchat.base", "version": "3.7.0" }],
  "system_info": { "os": "windows", "arch": "x86_64" },
  "settings": { "backup_format": "zip", "exclude_vpm_packages_from_backup": false }
}"#;

fn write(root: &Path, path: &str, content: impl AsRef<[u8]>) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn create_project(root: &Path) -> PathBuf {
    let project = root.join("Avatar Project");
    write(
        &project,
        "ProjectSettings/ProjectVersion.txt",
        "m_EditorVersion: 2022.3.22f1\nm_EditorVersionWithRevision: 2022.3.22f1 (887be4894c44)\n",
    );
    write(&project, "Packages/manifest.json", r#"{"dependencies":{}}"#);
    write(
        &project,
        "Packages/vpm-manifest.json",
        r#"{"dependencies":{"com.example.locked":{"version":"1.0.0"}},
            "locked":{"com.example.locked":{"version":"1.0.0","dependencies":{}}}}"#,
    );
    write(
        &project,
        "Packages/com.example.locked/package.json",
        r#"{"name":"com.example.locked","version":"1.0.0"}"#,
    );
    // Real text, since the levels compress synthetic data to almost the same size
    let text = concat!(
        include_str!("add_package_to_project.rs"),
        include_str!("resolve_project.rs"),
        include_str!("remove_package.rs"),
    );
    write(&project, "Assets/Scenes/Main.unity", text);
    write(&project, "Assets/\u{65e5}\u{672c}\u{8a9e}.txt", "unicode");
    write(&project, "Assets/empty.txt", "");
    std::fs::create_dir_all(project.join("Assets/Empty Folder")).unwrap();
    write(&project, "Library/LastSceneManagerSetup.txt", "scene");
    project
}

fn files(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, result: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            let name = name.replace('\\', "/");
            if path.is_dir() {
                result.insert(name, None);
                visit(root, &path, result);
            } else {
                result.insert(name, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

fn options(format: BackupFormat) -> BackupOptions {
    BackupOptions {
        format,
        exclude_vpm_packages: false,
        app_version: "1.2.3".into(),
    }
}

async fn write_zip(path: &Path, entries: &[(&str, &str)]) {
    let mut zip = ZipFileWriter::with_tokio(tokio::fs::File::create(path).await.unwrap());
    for (name, content) in entries {
        let entry = ZipEntryBuilder::new((*name).into(), Compression::Deflate);
        zip.write_entry_whole(entry, content.as_bytes())
            .await
            .unwrap();
    }
    zip.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn restored_project_is_same_as_original_for_all_formats() {
    let temp = tempfile::tempdir().unwrap();
    let project = create_project(temp.path());
    let original = files(&project);

    let mut sizes = Vec::new();
    for format in BackupFormat::ALL {
        let backup_dir = temp.path().join(format.as_str());
        std::fs::create_dir(&backup_dir).unwrap();

        let last_progress = Arc::new(Mutex::new(None));
        let last_progress_clone = last_progress.clone();
        let archive = create_backup(&project, &backup_dir, &options(format), move |progress| {
            *last_progress_clone.lock().unwrap() = Some(progress);
        })
        .await
        .unwrap();

        assert_eq!(archive.parent(), Some(backup_dir.as_path()));
        assert!(is_backup_archive(&archive));
        let progress = last_progress.lock().unwrap().clone().unwrap();
        assert_eq!(progress.proceed, original.len());
        assert_eq!(progress.total, original.len());
        assert_eq!(progress.written_bytes, progress.total_bytes);

        // The project must not be touched while creating the backup.
        assert_eq!(files(&project), original);

        let metadata = read_backup_metadata(&archive).await.unwrap().unwrap();
        assert_eq!(metadata.project_name, "Avatar Project");
        assert_eq!(metadata.project_path, project.to_str().unwrap());
        assert_eq!(metadata.backup_path, archive.to_str().unwrap());
        assert_eq!(metadata.alcom_version, "1.2.3");
        assert_eq!(metadata.unity_version.as_deref(), Some("2022.3.22f1"));
        assert_eq!(metadata.settings.backup_format, format.as_str());
        assert_eq!(metadata.vpm_dependencies["com.example.locked"], "1.0.0");
        assert_eq!(metadata.installed_packages.len(), 1);

        let restored = backup_dir.join("restored");
        let mut extracted_bytes = 0;
        let mut entries = 0;
        extract_backup(&archive, &restored, |progress| {
            assert!(progress.extracted_bytes <= progress.total_bytes);
            extracted_bytes = progress.extracted_bytes;
            entries = progress.proceed;
            assert!(entries <= progress.total);
        })
        .await
        .unwrap();
        assert_eq!(files(&restored), original);
        assert_eq!(entries, original.len() + 1, "all files and the metadata");
        assert!(extracted_bytes > progress.total_bytes);

        sizes.push(std::fs::metadata(&archive).unwrap().len());
    }

    let [store, fast, best] = sizes[..] else {
        unreachable!()
    };
    assert!(
        best < fast && fast < store,
        "store: {store}, fast: {fast}, best: {best}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn leaves_out_generated_files_and_excluded_packages() {
    let temp = tempfile::tempdir().unwrap();
    let project = create_project(temp.path());
    let mut expected = files(&project);
    write(&project, "Temp/UnityLockfile", "");
    write(&project, "Logs/log.txt", "log");
    write(&project, "Library/ArtifactDB", "cache");
    write(&project, ".git/HEAD", "ref");
    // The metadata of an older backup, extracted with another tool
    write(&project, "alcom.backup.json", METADATA_JSON);

    let options = BackupOptions {
        exclude_vpm_packages: true,
        ..options(BackupFormat::ZipFast)
    };
    let archive = create_backup(&project, temp.path(), &options, |_| {})
        .await
        .unwrap();

    let metadata = read_backup_metadata(&archive).await.unwrap().unwrap();
    assert_eq!(metadata.project_name, "Avatar Project");
    assert!(metadata.settings.exclude_vpm_packages_from_backup);

    let restored = temp.path().join("restored");
    extract_backup(&archive, &restored, |_| {}).await.unwrap();
    expected.remove("Packages/com.example.locked");
    expected.remove("Packages/com.example.locked/package.json");
    assert_eq!(files(&restored), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_backup_leaves_no_archive() {
    let temp = tempfile::tempdir().unwrap();
    let backups = temp.path().join("Backups");
    std::fs::create_dir(&backups).unwrap();

    let result = create_backup(
        &temp.path().join("Missing"),
        &backups,
        &options(BackupFormat::ZipFast),
        |_| {},
    )
    .await;

    assert!(result.is_err());
    assert!(files(&backups).is_empty());
}

#[tokio::test]
async fn reads_metadata_written_by_older_versions() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("backup.zip");

    write_zip(
        &archive,
        &[("Assets/a.txt", "a"), ("alcom.backup.json", METADATA_JSON)],
    )
    .await;
    let metadata = read_backup_metadata(&archive).await.unwrap().unwrap();
    assert_eq!(metadata.project_name, "Avatar");
    assert_eq!(metadata.created_at, 1767100000);
    assert_eq!(metadata.system_info.os, "windows");

    // packed again with the project folder
    write_zip(
        &archive,
        &[
            ("Avatar/Assets/a.txt", "a"),
            ("Avatar/alcom.backup.json", METADATA_JSON),
        ],
    )
    .await;
    let metadata = read_backup_metadata(&archive).await.unwrap().unwrap();
    assert_eq!(metadata.project_name, "Avatar");
}

#[tokio::test]
async fn prefers_metadata_at_the_root() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("backup.zip");
    let nested = METADATA_JSON.replace("\"Avatar\"", "\"Nested\"");
    write_zip(
        &archive,
        &[
            ("Assets/alcom.backup.json", &nested),
            ("alcom.backup.json", METADATA_JSON),
        ],
    )
    .await;

    let metadata = read_backup_metadata(&archive).await.unwrap().unwrap();
    assert_eq!(metadata.project_name, "Avatar");
}

#[tokio::test]
async fn archives_without_readable_metadata_have_none() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("backup.zip");

    write_zip(&archive, &[("Assets/a.txt", "a")]).await;
    assert_eq!(read_backup_metadata(&archive).await.unwrap(), None);

    write_zip(&archive, &[("alcom.backup.json", "{ broken")]).await;
    assert_eq!(read_backup_metadata(&archive).await.unwrap(), None);

    std::fs::write(&archive, "not a zip file").unwrap();
    assert_eq!(read_backup_metadata(&archive).await.unwrap(), None);

    assert!(
        read_backup_metadata(&temp.path().join("missing.zip"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn never_extracts_outside_of_the_destination() {
    let temp = tempfile::tempdir().unwrap();
    let archive = temp.path().join("backup.zip");
    write_zip(&archive, &[("../outside.txt", "bad")]).await;

    let result = extract_backup(&archive, &temp.path().join("restored"), |_| {}).await;

    assert!(result.is_err());
    assert!(!temp.path().join("outside.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn zip_best_is_written_at_level_9() {
    let temp = tempfile::tempdir().unwrap();
    let project = create_project(temp.path());
    let scene = "Assets/Scenes/Main.unity";
    let content = std::fs::read(project.join(scene)).unwrap();
    let size_at = async |option| {
        let entry = ZipEntryBuilder::new(scene.into(), Compression::Deflate)
            .deflate_option(option)
            .build();
        async_zip::base::write::compress(&entry, &content)
            .await
            .len() as u64
    };

    let archive = create_backup(
        &project,
        temp.path(),
        &options(BackupFormat::ZipBest),
        |_| {},
    )
    .await
    .unwrap();
    let file = tokio::fs::File::open(&archive).await.unwrap();
    let archive = ZipArchiveReader::open(futures::io::BufReader::new(file.compat()))
        .await
        .unwrap();
    let index = archive.find(scene.as_bytes()).unwrap().next().unwrap();
    let written = archive.cdrs()[index].compressed_size().unwrap();

    let level_9 = size_at(DeflateOption::Other(9)).await;
    let default = size_at(DeflateOption::Normal).await;
    println!("written: {written}, level 9: {level_9}, default level: {default}");
    assert_eq!(written, level_9);
    assert!(level_9 < default);
}
