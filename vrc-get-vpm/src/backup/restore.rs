/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::{BACKUP_METADATA_FILE_NAME, ExtractProgress, is_restorable_backup, open_archive};
use crate::io::{self, DefaultProjectIo};
use std::path::{Path, PathBuf};

/// The directory created by [`restore_backup`]
///
/// It is removed on drop until [`keep`](Self::keep) is called,
/// so nothing is left if a later step of restoring fails or is cancelled.
#[must_use]
#[derive(Debug)]
pub struct RestoredBackup {
    path: PathBuf,
    remove_on_drop: bool,
}

impl RestoredBackup {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn keep(mut self) {
        self.remove_on_drop = false;
    }
}

impl Drop for RestoredBackup {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Restores a backup archive to `destination`, which must not exist.
///
/// The files are extracted to a temporary directory next to `destination` and moved at last,
/// so there is never an incomplete project at `destination`.
/// The metadata describes the archive, not the project, so it is not restored.
pub async fn restore_backup(
    archive: &Path,
    destination: &Path,
    on_progress: impl FnMut(ExtractProgress<'_>),
) -> io::Result<RestoredBackup> {
    if !is_restorable_backup(archive) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("only zip backups can be restored: {}", archive.display()),
        ));
    }
    ensure_not_exists(destination)?;
    let reader = open_archive(archive).await?;

    let parent = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".alcom-restore-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir(&temporary)?;
    let mut restored = RestoredBackup {
        path: temporary,
        remove_on_drop: true,
    };

    crate::utils::extract_zip_with_progress(
        reader,
        &DefaultProjectIo::new(restored.path().into()),
        Path::new(""),
        on_progress,
    )
    .await?;
    match std::fs::remove_file(restored.path().join(BACKUP_METADATA_FILE_NAME)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }

    ensure_not_exists(destination)?;
    std::fs::rename(restored.path(), destination)?;
    restored.path = destination.into();
    Ok(restored)
}

fn ensure_not_exists(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
