/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::{ResultExt, absolute_path};
use clap::{Parser, Subcommand};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use vrc_get_vpm::backup::{
    BackupFormat, BackupOptions, create_backup, extract_backup, format_bytes, is_backup_archive,
    read_backup_metadata,
};
use vrc_get_vpm::environment::Settings;
use vrc_get_vpm::io::DefaultEnvironmentIo;

/// Manage project backups (list, create, restore, inspect metadata, delete)
#[derive(Subcommand)]
pub enum Backup {
    List(List),
    Create(Create),
    Restore(Restore),
    Info(Info),
    Delete(Delete),
}

multi_command!(Backup is List, Create, Restore, Info, Delete);

async fn load_settings() -> Settings {
    Settings::load(&DefaultEnvironmentIo::new_default())
        .await
        .exit_context("loading settings")
}

/// Shows the progress on a single line. Prints nothing if the output is not a terminal.
fn show_progress(message: &str) {
    let mut stdout = std::io::stdout();
    if stdout.is_terminal() {
        let _ = write!(stdout, "\r\x1b[K{message}");
        let _ = stdout.flush();
    }
}

/// List backup archives in the configured Backup directory
#[derive(Parser)]
#[command(author, version)]
pub struct List {}

impl List {
    pub async fn run(self) {
        let settings = load_settings().await;
        let Some(backup_dir) = settings.project_backup_path().map(Path::new) else {
            exit_with!("no backup directory is configured")
        };
        println!("Backup directory: {}", backup_dir.display());

        let mut entries = tokio::fs::read_dir(backup_dir)
            .await
            .exit_context("reading the backup directory");
        let mut archives = Vec::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .exit_context("reading the backup directory")
        {
            let path = entry.path();
            if path.is_file() && is_backup_archive(&path) {
                archives.push(path);
            }
        }
        archives.sort();

        if archives.is_empty() {
            println!("No backup archives found.");
        }
        for path in archives {
            let size = tokio::fs::metadata(&path).await.map_or(0, |x| x.len());
            print!(
                "- {} ({})",
                path.file_name().unwrap_or_default().display(),
                format_bytes(size)
            );
            if let Ok(Some(metadata)) = read_backup_metadata(&path).await {
                print!(
                    " [Project: {}, Unity: {}, ALCOM v{}]",
                    metadata.project_name,
                    metadata.unity_version.as_deref().unwrap_or("Unknown"),
                    metadata.alcom_version
                );
            }
            println!();
        }
    }
}

/// Create a backup zip archive for a Unity project
#[derive(Parser)]
#[command(author, version)]
pub struct Create {
    /// Path to Unity project
    #[arg(default_value = ".")]
    project_path: PathBuf,
    /// Directory to create the archive in. By default, the configured Backup directory will be used
    #[arg(short = 'o', long)]
    output: Option<PathBuf>,
    /// Format of the archive. One of zip-store, zip-fast, or zip-best
    #[arg(short = 'f', long, default_value_t = BackupFormat::ZipFast)]
    format: BackupFormat,
    /// Do not include the packages installed from repositories
    #[arg(long)]
    exclude_vpm_packages: bool,
}

impl Create {
    pub async fn run(self) {
        let project_path = std::path::absolute(&self.project_path)
            .exit_context("getting the absolute path of the project");
        if !project_path.join("ProjectSettings").is_dir() {
            exit_with!("{} is not a Unity project", project_path.display());
        }
        let backup_dir = match self.output {
            Some(output) => absolute_path(output),
            None => match load_settings().await.project_backup_path() {
                Some(path) => PathBuf::from(path),
                None => exit_with!("no backup directory is configured. specify one with --output"),
            },
        };
        tokio::fs::create_dir_all(&backup_dir)
            .await
            .exit_context("creating the backup directory");

        println!("Creating backup of {}...", project_path.display());
        let options = BackupOptions {
            format: self.format,
            exclude_vpm_packages: self.exclude_vpm_packages,
            app_version: concat!(env!("CARGO_PKG_VERSION"), " (vrc-get)").to_string(),
        };
        let result = create_backup(&project_path, &backup_dir, &options, |progress| {
            show_progress(&format!("{} / {}", progress.proceed, progress.total));
        })
        .await;
        show_progress("");
        let path = result.exit_context("creating the backup");
        println!("Created {}", path.display());
    }
}

/// Inspect and display metadata for a backup archive
#[derive(Parser)]
#[command(author, version)]
pub struct Info {
    /// Path to backup archive (.zip)
    backup_path: PathBuf,
}

impl Info {
    pub async fn run(self) {
        let Some(metadata) = read_backup_metadata(&self.backup_path)
            .await
            .exit_context("reading the backup")
        else {
            println!("No ALCOM metadata file (alcom.backup.json) found in archive.");
            return;
        };

        println!("Backup Archive Metadata:");
        println!("  Project Name:    {}", metadata.project_name);
        println!("  Original Path:   {}", metadata.project_path);
        println!("  Created At:      {}", metadata.created_at_iso);
        println!("  ALCOM Version:   {}", metadata.alcom_version);
        println!(
            "  Unity Version:   {}",
            metadata.unity_version.as_deref().unwrap_or("Unknown")
        );
        println!(
            "  System Info:     {} / {}",
            metadata.system_info.os, metadata.system_info.arch
        );
        println!("  Backup Format:   {}", metadata.settings.backup_format);
        println!(
            "  Excluded VPM:    {}",
            metadata.settings.exclude_vpm_packages_from_backup
        );
        if !metadata.vpm_dependencies.is_empty() {
            println!("  VPM Dependencies:");
            for (package, version) in &metadata.vpm_dependencies {
                println!("    - {package} @ {version}");
            }
        }
    }
}

/// Restore a backup archive into a new directory
#[derive(Parser)]
#[command(author, version)]
pub struct Restore {
    /// Path to backup archive (.zip)
    backup_path: PathBuf,
    /// Path to the directory to create. By default, it's created in the default project directory
    dest_path: Option<PathBuf>,
}

impl Restore {
    pub async fn run(self) {
        let target_dir = match self.dest_path {
            Some(path) => path,
            None => {
                let settings = load_settings().await;
                let Some(projects_dir) = settings.default_project_path() else {
                    exit_with!("no default project directory is configured. specify a destination")
                };
                let Some(name) = self.backup_path.file_stem() else {
                    exit_with!("invalid backup path: {}", self.backup_path.display())
                };
                Path::new(projects_dir).join(name)
            }
        };

        let metadata = read_backup_metadata(&self.backup_path)
            .await
            .exit_context("reading the backup");

        if let Some(parent) = target_dir.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .exit_context("creating the parent directory");
        }
        // This fails if the directory exists, so we never overwrite another project.
        tokio::fs::create_dir(&target_dir)
            .await
            .exit_context(&format!("creating {}", target_dir.display()));

        println!(
            "Restoring backup {} to {}...",
            self.backup_path.display(),
            target_dir.display()
        );
        if let Some(metadata) = metadata {
            println!("- Project Name: {}", metadata.project_name);
            println!(
                "- Unity Version: {}",
                metadata.unity_version.as_deref().unwrap_or("Unknown")
            );
        }

        let result = extract_backup(&self.backup_path, &target_dir, |progress| {
            show_progress(&format!(
                "Extracting ({}/{}): {} / {}",
                progress.proceed,
                progress.total,
                format_bytes(progress.extracted_bytes),
                format_bytes(progress.total_bytes),
            ));
        })
        .await;
        show_progress("");
        if let Err(e) = result {
            // We have created the directory just before, so there is nothing of the user in it.
            let _ = tokio::fs::remove_dir_all(&target_dir).await;
            exit_with!("error extracting the backup: {e}");
        }
        println!("Restored the backup to {}", target_dir.display());
    }
}

/// Delete a backup archive
#[derive(Parser)]
#[command(author, version)]
pub struct Delete {
    /// Path to backup archive (.zip)
    backup_path: PathBuf,
}

impl Delete {
    pub async fn run(self) {
        if !is_backup_archive(&self.backup_path) {
            exit_with!("not a backup archive: {}", self.backup_path.display());
        }
        tokio::fs::remove_file(&self.backup_path)
            .await
            .exit_context(&format!("deleting {}", self.backup_path.display()));
        println!("Deleted backup: {}", self.backup_path.display());
    }
}
