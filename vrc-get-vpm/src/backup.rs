/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

//! Backup archives of projects, and the metadata embedded in them.

mod compressor;
mod create;
mod project_files;

use crate::io::{self, DefaultProjectIo};
pub use crate::utils::ExtractProgress;
use async_zip::base::read1::seek::ZipArchiveReader;
use futures::prelude::*;
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use tokio_util::compat::{Compat, TokioAsyncReadCompatExt};

pub use create::{BackupFormat, BackupOptions, BackupProgress, UnknownBackupFormat, create_backup};
pub use project_files::{FileSystemTree, collect_notable_project_files_tree};

/// The name of the metadata file at the root of a backup archive.
pub const BACKUP_METADATA_FILE_NAME: &str = "alcom.backup.json";

// The metadata is a small json file. This prevents a broken archive from eating the memory.
const MAX_METADATA_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlcomSystemInfo {
    pub os: String,
    pub arch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlcomBackupSettings {
    pub backup_format: String,
    pub exclude_vpm_packages_from_backup: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlcomPackageInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlcomBackupMetadata {
    pub version: u32,
    pub created_at: u64,
    pub created_at_iso: String,
    pub alcom_version: String,
    pub project_name: String,
    pub project_path: String,
    pub backup_path: String,
    pub unity_version: Option<String>,
    pub vpm_dependencies: BTreeMap<String, String>,
    pub installed_packages: Vec<AlcomPackageInfo>,
    pub system_info: AlcomSystemInfo,
    pub settings: AlcomBackupSettings,
}

async fn open_archive(path: &Path) -> io::Result<futures::io::BufReader<Compat<tokio::fs::File>>> {
    let file = tokio::fs::File::open(path).await?;
    Ok(futures::io::BufReader::new(file.compat()))
}

/// Reads the metadata of a backup archive.
///
/// Returns `None` if the file is not a zip archive or has no readable metadata,
/// like backups created by VCC or older versions of ALCOM.
pub async fn read_backup_metadata(path: &Path) -> io::Result<Option<AlcomBackupMetadata>> {
    let mut archive = match ZipArchiveReader::open(open_archive(path).await?).await {
        Ok(archive) => archive,
        Err(e) => {
            debug!("{} is not a readable zip file: {e}", path.display());
            return Ok(None);
        }
    };

    // The archive may be packed again with the project directory at the root.
    let nested_name = format!("/{BACKUP_METADATA_FILE_NAME}");
    let names = || (archive.cdrs().iter()).map(|x| x.insecure_file_name.as_str().unwrap_or(""));
    let Some(index) = names()
        .position(|name| name == BACKUP_METADATA_FILE_NAME)
        .or_else(|| names().position(|name| name.ends_with(&nested_name)))
    else {
        return Ok(None);
    };

    let mut json = Vec::new();
    let result = match archive.file(index).await {
        Ok(file) => file.take(MAX_METADATA_SIZE).read_to_end(&mut json).await,
        Err(e) => Err(io::Error::other(e)),
    };
    if let Err(e) = result {
        warn!("cannot read backup metadata of {}: {e}", path.display());
        return Ok(None);
    }

    Ok(serde_json::from_slice(&json)
        .inspect_err(|e| warn!("invalid backup metadata in {}: {e}", path.display()))
        .ok())
}

/// Whether the file name looks like a backup archive.
pub fn is_backup_archive(path: &Path) -> bool {
    // VCC and older versions of ALCOM could create other archives than zip
    path.extension().is_some_and(|extension| {
        ["zip", "tar", "gz"]
            .iter()
            .any(|x| extension.eq_ignore_ascii_case(x))
    })
}

pub fn format_bytes(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    if b < K {
        format!("{bytes} B")
    } else if b < K * K {
        format!("{:.2} KB", b / K)
    } else if b < K * K * K {
        format!("{:.2} MB", b / (K * K))
    } else {
        format!("{:.2} GB", b / (K * K * K))
    }
}

/// Extracts a backup archive to `destination`, which should be a new directory.
///
/// The metadata describes the archive, not the project, so it is not left in `destination`.
pub async fn extract_backup(
    archive: &Path,
    destination: &Path,
    on_progress: impl FnMut(ExtractProgress<'_>),
) -> io::Result<()> {
    crate::utils::extract_zip_with_progress(
        open_archive(archive).await?,
        &DefaultProjectIo::new(destination.into()),
        Path::new(""),
        on_progress,
    )
    .await?;

    match tokio::fs::remove_file(destination.join(BACKUP_METADATA_FILE_NAME)).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
