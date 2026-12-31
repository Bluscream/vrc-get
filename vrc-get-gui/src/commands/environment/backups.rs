/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use crate::commands::async_command::*;
use crate::commands::prelude::*;
use crate::commands::project::TauriPendingProjectChanges;
use crate::utils::{default_project_path, project_backup_path};
use specta::Type;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use tauri::{AppHandle, State, Window};
use vrc_get_vpm::backup::{
    AlcomBackupMetadata, extract_backup, format_bytes, is_backup_archive, read_backup_metadata,
};
use vrc_get_vpm::environment::ProjectManagement;
use vrc_get_vpm::io::DefaultEnvironmentIo;

#[derive(Debug, Clone, serde::Serialize, Type)]
pub struct TauriRestoreBackupProgress {
    pub total: usize,
    pub proceed: usize,
    pub last_proceed: String,
    #[serde(default)]
    pub read_bytes: u64,
    #[serde(default)]
    pub total_bytes: u64,
    #[serde(default)]
    pub bytes_per_sec: u64,
}

#[derive(serde::Serialize, Type)]
pub struct TauriBackupInfo {
    pub file_name: String,
    pub path: String,
    pub size_bytes: u64,
    pub last_modified: u64,
}

#[derive(Clone, serde::Serialize, Type)]
pub struct TauriRestoreResult {
    pub dest_path: String,
    pub should_resolve: bool,
    pub pending_changes: Option<TauriPendingProjectChanges>,
    pub missing_dependencies: Vec<String>,
}

#[derive(serde::Serialize, Type)]
pub struct TauriBackupMetadata {
    created_at: u64,
    alcom_version: String,
    os: String,
    project_name: String,
    project_path: String,
    unity_version: Option<String>,
    vpm_dependencies: BTreeMap<String, String>,
    exclude_vpm_packages: bool,
}

impl From<AlcomBackupMetadata> for TauriBackupMetadata {
    fn from(value: AlcomBackupMetadata) -> Self {
        Self {
            created_at: value.created_at,
            alcom_version: value.alcom_version,
            os: value.system_info.os,
            project_name: value.project_name,
            project_path: value.project_path,
            unity_version: value.unity_version,
            vpm_dependencies: value.vpm_dependencies,
            exclude_vpm_packages: value.settings.exclude_vpm_packages_from_backup,
        }
    }
}

#[tauri::command]
#[specta::specta]
pub async fn environment_read_backup_metadata(
    backup_path: String,
) -> Result<Option<TauriBackupMetadata>, RustError> {
    let path = PathBuf::from(backup_path);
    let metadata = read_backup_metadata(&path)
        .await
        .map_err(|e| RustError::unrecoverable_str(format!("Failed to read metadata: {e}")))?;
    Ok(metadata.map(Into::into))
}

#[tauri::command]
#[specta::specta]
pub async fn environment_delete_backup(backup_path: String) -> Result<(), RustError> {
    let path = Path::new(&backup_path);
    if !path.exists() {
        return Err(RustError::unrecoverable_str(format!(
            "Backup file does not exist: {backup_path}"
        )));
    }
    if !is_backup_archive(path) {
        return Err(RustError::unrecoverable_str(format!(
            "Not a backup file: {backup_path}"
        )));
    }
    tokio::fs::remove_file(path).await?;
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn environment_list_backups(
    settings: State<'_, SettingsState>,
    io: State<'_, DefaultEnvironmentIo>,
) -> Result<Vec<TauriBackupInfo>, RustError> {
    let mut settings = settings.load_mut(io.inner()).await?;
    let backup_dir = project_backup_path(&mut settings).to_string();
    settings.maybe_save().await?;

    let backup_path = Path::new(&backup_dir);
    if !backup_path.exists() {
        return Ok(Vec::new());
    }

    let mut result = Vec::new();
    let mut read_dir = tokio::fs::read_dir(backup_path).await?;
    while let Some(entry) = read_dir.next_entry().await? {
        let path = entry.path();
        if !path.is_file() || !is_backup_archive(&path) {
            continue;
        }
        let metadata = entry.metadata().await?;
        let last_modified = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        result.push(TauriBackupInfo {
            file_name: entry.file_name().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            size_bytes: metadata.len(),
            last_modified,
        });
    }

    result.sort_by_key(|backup| std::cmp::Reverse(backup.last_modified));
    Ok(result)
}

/// Creates the directory to restore a backup into.
///
/// `name` comes from the user or from the metadata of the archive, so it must not lead out of `parent`.
async fn create_restore_directory(parent: &Path, name: &str) -> Result<PathBuf, RustError> {
    let mut components = Path::new(name).components();
    let (Some(Component::Normal(name)), None) = (components.next(), components.next()) else {
        return Err(RustError::unrecoverable_str(format!(
            "Invalid project folder name: {name}"
        )));
    };

    let dest_dir = parent.join(name);
    crate::commands::create_dir_all_with_err(parent).await?;
    match tokio::fs::create_dir(&dest_dir).await {
        Ok(()) => Ok(dest_dir),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(RustError::unrecoverable_str(format!(
                "Target project directory already exists: {}",
                dest_dir.display()
            )))
        }
        Err(e) => Err(e.into()),
    }
}

#[tauri::command]
#[specta::specta]
pub async fn environment_restore_backup(
    app_handle: AppHandle,
    window: Window,
    channel: String,
    zip_path: String,
    custom_name: Option<String>,
) -> Result<AsyncCallResult<TauriRestoreBackupProgress, TauriRestoreResult>, RustError> {
    async_command(channel, window, async move {
        With::<TauriRestoreBackupProgress>::continue_async(move |ctx| async move {
            let settings = ctx.state::<SettingsState>();
            let packages = ctx.state::<PackagesState>();
            let config = ctx.state::<GuiConfigState>();
            let changes = ctx.state::<ChangesState>();
            let io = ctx.state::<DefaultEnvironmentIo>();
            let http = ctx.state::<reqwest::Client>();

            let zip_path = Path::new(&zip_path);
            if !zip_path.exists() {
                return Err(RustError::unrecoverable_str(format!(
                    "Backup file does not exist: {}",
                    zip_path.display()
                )));
            }

            let projects_dir = {
                let mut settings = settings.load_mut(io.inner()).await?;
                let projects_dir = PathBuf::from(default_project_path(&mut settings));
                settings.maybe_save().await?;
                projects_dir
            };

            let folder_name = custom_name
                .or_else(|| Some(zip_path.file_stem()?.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "RestoredProject".to_string());
            let dest_dir = create_restore_directory(&projects_dir, &folder_name).await?;

            if let Err(e) = extract_with_progress(zip_path, &dest_dir, &ctx).await {
                // We have created the directory just before, so there is nothing of the user in it.
                tokio::fs::remove_dir_all(&dest_dir).await.ok();
                return Err(e);
            }

            let dest_path = dest_dir.to_string_lossy().into_owned();
            let unity_project = load_project(dest_path.clone()).await?;

            {
                let settings_mut = settings.extern_mutation().await;
                let mut projects = ProjectManagement::start(io.inner()).await?;
                projects
                    .add_projects(std::slice::from_ref(&unity_project))
                    .await?;
                settings_mut.finish();
            }

            if !unity_project.should_resolve() {
                return Ok(TauriRestoreResult {
                    dest_path,
                    should_resolve: false,
                    pending_changes: None,
                    missing_dependencies: Vec::new(),
                });
            }

            let packages = packages
                .load(settings.inner(), &io, &http, &config, app_handle)
                .await?;
            let mut missing_dependencies = Vec::new();
            let missing_dependencies_ref = &mut missing_dependencies;
            let unity_project = &unity_project;

            let pending_changes = changes
                .build_changes_no_list(
                    &packages,
                    |collection| async move {
                        let (changes, missing) = unity_project
                            .resolve_request_partial(collection, true)
                            .await?;
                        *missing_dependencies_ref = missing
                            .into_iter()
                            .map(|(package, range)| format!("{package}@{range}"))
                            .collect();
                        Ok::<_, RustError>(changes)
                    },
                    TauriPendingProjectChanges::new,
                )
                .await?;

            Ok(TauriRestoreResult {
                dest_path,
                should_resolve: true,
                pending_changes: Some(pending_changes).filter(|c| !c.is_empty()),
                missing_dependencies,
            })
        })
    })
    .await
}

async fn extract_with_progress(
    archive: &Path,
    destination: &Path,
    ctx: &AsyncCommandContext<TauriRestoreBackupProgress>,
) -> Result<(), RustError> {
    const EMIT_INTERVAL: Duration = Duration::from_millis(150);

    let start_time = Instant::now();
    let mut last_emit = start_time;

    extract_backup(archive, destination, |progress| {
        if last_emit.elapsed() < EMIT_INTERVAL && progress.proceed != progress.total {
            return;
        }
        last_emit = Instant::now();

        let bytes_per_sec =
            (progress.extracted_bytes as f64 / start_time.elapsed().as_secs_f64().max(0.05)) as u64;

        let _ = ctx.emit(TauriRestoreBackupProgress {
            total: progress.total,
            proceed: progress.proceed,
            last_proceed: format!(
                "Extracting backup archive ({} / {}) [{}/s]",
                format_bytes(progress.extracted_bytes),
                format_bytes(progress.total_bytes),
                format_bytes(bytes_per_sec)
            ),
            read_bytes: progress.extracted_bytes,
            total_bytes: progress.total_bytes,
            bytes_per_sec,
        });
    })
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restores_only_into_a_new_directory_inside_the_projects_directory() {
        let temp = tempfile::tempdir().unwrap();
        let projects = temp.path().join("Projects");

        for bad in ["", ".", "..", "../outside", "nested/name", "/absolute"] {
            assert!(
                create_restore_directory(&projects, bad).await.is_err(),
                "{bad:?} must be rejected"
            );
        }

        let created = create_restore_directory(&projects, "Avatar").await.unwrap();
        assert_eq!(created, projects.join("Avatar"));
        assert!(created.is_dir());
        assert!(create_restore_directory(&projects, "Avatar").await.is_err());
    }
}
