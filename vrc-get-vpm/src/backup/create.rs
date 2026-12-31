/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::compressor::{OnProgress, parallel_compress_zip};
use super::{
    AlcomBackupMetadata, AlcomBackupSettings, AlcomPackageInfo, AlcomSystemInfo,
    BACKUP_METADATA_FILE_NAME, collect_notable_project_files_tree,
};
use crate::UnityProject;
use crate::io::{self, DefaultProjectIo};
use async_zip::{Compression, DeflateOption};
use log::info;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupFormat {
    /// Zip without compression
    ZipStore,
    /// Zip with the fastest compression
    ZipFast,
    /// Zip with the best compression
    ZipBest,
}

impl BackupFormat {
    pub const ALL: [BackupFormat; 3] = [Self::ZipStore, Self::ZipFast, Self::ZipBest];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ZipStore => "zip-store",
            Self::ZipFast => "zip-fast",
            Self::ZipBest => "zip-best",
        }
    }

    fn compression(self) -> (Compression, DeflateOption) {
        // Not `DeflateOption::Fast` and `Maximum`: async_zip compresses at the default level for them.
        match self {
            Self::ZipStore => (Compression::Stored, DeflateOption::Normal), // the option is unused
            Self::ZipFast => (Compression::Deflate, DeflateOption::Other(1)),
            Self::ZipBest => (Compression::Deflate, DeflateOption::Other(9)),
        }
    }
}

impl fmt::Display for BackupFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownBackupFormat(());

impl fmt::Display for UnknownBackupFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected one of zip-store, zip-fast, or zip-best")
    }
}

impl std::error::Error for UnknownBackupFormat {}

impl FromStr for BackupFormat {
    type Err = UnknownBackupFormat;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("default") {
            return Ok(Self::ZipFast);
        }
        (Self::ALL.into_iter())
            .find(|format| s.eq_ignore_ascii_case(format.as_str()))
            .ok_or(UnknownBackupFormat(()))
    }
}

#[derive(Debug, Clone)]
pub struct BackupOptions {
    pub format: BackupFormat,
    /// Leave out the packages that can be installed again from repositories
    pub exclude_vpm_packages: bool,
    /// The version of the application creating the backup
    pub app_version: String,
}

/// The progress of [`create_backup`]
#[derive(Debug, Clone)]
pub struct BackupProgress {
    pub total: usize,
    pub proceed: usize,
    pub last_proceed: String,
    pub written_bytes: u64,
    pub total_bytes: u64,
    pub bytes_per_sec: u64,
}

/// The backup created by [`create_backup`]
#[derive(Debug, Clone)]
pub struct CreatedBackup {
    pub path: PathBuf,
    /// The relative paths of the entries that cannot be stored in the archive:
    /// links and files with a non-unicode name.
    pub skipped: Vec<String>,
}

/// Creates a backup of the project in `backup_dir`.
///
/// `project_dir` must be absolute. No incomplete archive is left if this fails or is cancelled.
pub async fn create_backup(
    project_dir: &Path,
    backup_dir: &Path,
    options: &BackupOptions,
    on_progress: impl Fn(BackupProgress) + Send + Sync + 'static,
) -> io::Result<CreatedBackup> {
    let project_name = (project_dir.file_name().and_then(|x| x.to_str())).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid project path: {}", project_dir.display()),
        )
    })?;

    let backup_path = backup_dir.join(format!(
        "{project_name}-{timestamp}.zip",
        timestamp = jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H-%M-%S"),
    ));
    let skipped = write_archive(
        project_dir,
        project_name,
        &backup_path,
        options,
        Arc::new(on_progress),
    )
    .await?;

    Ok(CreatedBackup {
        path: backup_path,
        skipped,
    })
}

/// Creates the archive at `backup_path`, and returns the skipped entries.
async fn write_archive(
    project_dir: &Path,
    project_name: &str,
    backup_path: &Path,
    options: &BackupOptions,
    on_progress: OnProgress,
) -> io::Result<Vec<String>> {
    let metadata = collect_metadata(project_dir, project_name, backup_path, options).await;
    let metadata = serde_json::to_vec_pretty(&metadata)?;

    info!("Collecting files to backup {}...", project_dir.display());
    let start = Instant::now();
    let file_tree = collect_notable_project_files_tree(
        project_dir.to_path_buf(),
        options.exclude_vpm_packages,
        true,
    )
    .await?;
    info!(
        "Collecting files took {}, starting creating archive with {} files...",
        start.elapsed().as_secs_f64(),
        file_tree.count_all(),
    );

    let skipped = file_tree.skipped();

    // RemoveOnDrop is only for the file we have created, never for an archive created by others.
    // Not the async version, since it might create the file after we are cancelled.
    let file = std::fs::File::create_new(backup_path)?;
    let remove_on_drop = RemoveOnDrop(backup_path);
    let (compression, deflate_option) = options.format.compression();
    parallel_compress_zip(
        (BACKUP_METADATA_FILE_NAME, &metadata),
        file_tree,
        file.into(),
        compression,
        deflate_option,
        on_progress,
    )
    .await?;
    std::mem::forget(remove_on_drop);

    info!("backup finished in {:?}", start.elapsed());
    Ok(skipped)
}

async fn collect_metadata(
    project_dir: &Path,
    project_name: &str,
    backup_path: &Path,
    options: &BackupOptions,
) -> AlcomBackupMetadata {
    // We also create backups of projects we cannot read, without the information of the project.
    let project = UnityProject::load(DefaultProjectIo::new(project_dir.into()))
        .await
        .ok();
    let now = jiff::Timestamp::now();

    AlcomBackupMetadata {
        version: 1,
        created_at: now.as_second().unsigned_abs(),
        created_at_iso: now.to_string(),
        alcom_version: options.app_version.clone(),
        project_name: project_name.to_string(),
        project_path: project_dir.to_string_lossy().into_owned(),
        backup_path: backup_path.to_string_lossy().into_owned(),
        unity_version: project.as_ref().map(|x| x.unity_version().to_string()),
        vpm_dependencies: (project.iter())
            .flat_map(|x| x.locked_packages())
            .map(|x| (x.name().to_string(), x.version().to_string()))
            .collect(),
        installed_packages: (project.iter())
            .flat_map(|x| x.installed_packages())
            .map(|(name, package)| AlcomPackageInfo {
                name: name.to_string(),
                version: package.version().to_string(),
            })
            .collect(),
        system_info: AlcomSystemInfo {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
        },
        settings: AlcomBackupSettings {
            backup_format: options.format.to_string(),
            exclude_vpm_packages_from_backup: options.exclude_vpm_packages,
        },
    }
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_formats_in_the_settings() {
        assert_eq!("default".parse(), Ok(BackupFormat::ZipFast));
        assert_eq!("ZIP-Best".parse(), Ok(BackupFormat::ZipBest));
        for format in BackupFormat::ALL {
            assert_eq!(format.as_str().parse(), Ok(format));
        }
        assert!("tar".parse::<BackupFormat>().is_err());
    }

    #[tokio::test]
    async fn never_touches_an_archive_created_by_others() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("Project");
        std::fs::create_dir_all(project.join("Assets")).unwrap();
        let archive = temp.path().join("archive.zip");
        std::fs::write(&archive, "of another backup").unwrap();
        let options = BackupOptions {
            format: BackupFormat::ZipFast,
            exclude_vpm_packages: false,
            app_version: "1.0.0".into(),
        };

        let error = write_archive(&project, "Project", &archive, &options, Arc::new(|_| {}))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&archive).unwrap(), b"of another backup");
    }

    #[test]
    fn uses_explicit_compression_levels() {
        // async_zip ignores `Fast` and `Maximum`, so the level must be a number
        assert!(matches!(
            BackupFormat::ZipStore.compression().0,
            Compression::Stored
        ));
        assert!(matches!(
            BackupFormat::ZipFast.compression(),
            (Compression::Deflate, DeflateOption::Other(1))
        ));
        assert!(matches!(
            BackupFormat::ZipBest.compression(),
            (Compression::Deflate, DeflateOption::Other(9))
        ));
    }
}
