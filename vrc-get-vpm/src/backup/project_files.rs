/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::BACKUP_METADATA_FILE_NAME;
use crate::UnityProject;
use crate::io::{self, DefaultProjectIo};
use futures::future::try_join_all;
use log::warn;
use std::ffi::OsString;
use std::fs::FileType;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Debug)]
pub struct FileSystemTree {
    relative_path: String,
    absolute_path: PathBuf,
    // the size when the directory was listed, so it may be outdated. 0 for directories
    size: u64,
    children: Vec<FileSystemTree>,
    // relative paths of the entries of this directory we cannot process
    skipped: Vec<String>,
}

impl FileSystemTree {
    fn new_file(relative_path: String, absolute_path: PathBuf, size: u64) -> Self {
        assert!(!relative_path.is_empty() && !relative_path.ends_with('/'));
        Self {
            relative_path,
            absolute_path,
            size,
            children: Vec::new(),
            skipped: Vec::new(),
        }
    }

    fn new_dir(
        relative_path: String,
        absolute_path: PathBuf,
        children: Vec<FileSystemTree>,
        skipped: Vec<String>,
    ) -> Self {
        assert!(relative_path.is_empty() || relative_path.ends_with('/'));
        Self {
            relative_path,
            absolute_path,
            size: 0,
            children,
            skipped,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.relative_path.is_empty() || self.relative_path.ends_with('/')
    }

    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }

    pub fn absolute_path(&self) -> &Path {
        &self.absolute_path
    }

    /// The size of the file when the tree was collected.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The total size of all files in the tree.
    pub fn total_size(&self) -> u64 {
        self.recursive().map(Self::size).sum()
    }

    pub fn recursive(&self) -> FileSystemTreeRecursive<'_> {
        FileSystemTreeRecursive {
            stack: vec![(self, 0)],
        }
    }

    #[allow(dead_code)]
    pub fn iter(&self) -> FileSystemTreeIter<'_> {
        FileSystemTreeIter {
            back: self.children.iter(),
        }
    }

    /// Relative paths of the entries that are not in the tree since we cannot process them:
    /// links and files with a non-unicode name. Entries excluded on purpose are not included.
    pub fn skipped(&self) -> Vec<String> {
        std::iter::once(self)
            .chain(self.recursive())
            .flat_map(|tree| tree.skipped.iter().cloned())
            .collect()
    }

    /// Count all files and directories in the tree excluding the root
    pub fn count_all(&self) -> usize {
        self.recursive().count()
    }
}

pub struct FileSystemTreeRecursive<'a> {
    stack: Vec<(&'a FileSystemTree, usize)>,
}

impl<'a> Iterator for FileSystemTreeRecursive<'a> {
    type Item = &'a FileSystemTree;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (tree, index) = self.stack.pop()?;

            if index < tree.children.len() {
                self.stack.push((tree, index + 1));
                let new_ent = &tree.children[index];
                self.stack.push((new_ent, 0));
                return Some(new_ent);
            }
        }
    }
}

pub struct FileSystemTreeIter<'a> {
    back: std::slice::Iter<'a, FileSystemTree>,
}

impl<'a> Iterator for FileSystemTreeIter<'a> {
    type Item = &'a FileSystemTree;

    fn next(&mut self) -> Option<Self::Item> {
        self.back.next()
    }
}

struct ListedEntry {
    name: OsString,
    path: PathBuf,
    file_type: FileType,
    size: u64,
}

/// Lists the directory with everything we need to know about the entries.
///
/// This is a single blocking call instead of asynchronous calls for each entry, and on Windows the
/// listing has all the information, so no file is accessed. Projects have thousands of files, and
/// a slow drive or a low I/O priority makes every access slow.
fn list_directory(path: &Path) -> io::Result<Vec<ListedEntry>> {
    std::fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            let file_type = entry.file_type()?;
            Ok(ListedEntry {
                name: entry.file_name(),
                path: entry.path(),
                file_type,
                size: if file_type.is_file() {
                    entry.metadata()?.len()
                } else {
                    0
                },
            })
        })
        .collect()
}

pub async fn collect_notable_project_files_tree(
    path_buf: PathBuf,
    exclude_vpm: bool,
    backup: bool,
) -> io::Result<FileSystemTree> {
    // relative path must end with '/' or empty
    async fn read_dir_to_tree(
        relative: String,
        absolute: PathBuf,
        excluded_packages: &[String],
        backup: bool,
        semaphore: Arc<Semaphore>,
    ) -> io::Result<FileSystemTree> {
        // we have semaphore to limit simultaneous file access.
        let semaphore_scope = semaphore.acquire().await.unwrap();
        let listed = tokio::task::spawn_blocking({
            let absolute = absolute.clone();
            move || list_directory(&absolute)
        })
        .await??;

        // relative, entry, is_dir
        let mut entries = Vec::new();
        let mut skipped = Vec::new();

        for entry in listed {
            let Ok(file_name) = entry.name.clone().into_string() else {
                // non-utf8 file name
                warn!("skipping non-utf8 file name: {}", entry.path.display());
                if !(backup && relative.starts_with_ascii_ignore("library")) {
                    skipped.push(format!("{relative}{}", entry.name.to_string_lossy()));
                }
                continue;
            };
            log::trace!("process: {relative}{file_name}");

            if entry.file_type.is_symlink() {
                // skip symlink
                // TODO: further handling
                warn!("skipping symlink: {}", entry.path.display());
                if !is_generated(&relative, &file_name, backup) {
                    skipped.push(format!("{relative}{file_name}"));
                }
                continue;
            }

            let (new_relative, is_dir) = if entry.file_type.is_dir() {
                let lower_name = file_name.to_ascii_lowercase();
                if relative.is_empty() {
                    match lower_name.as_str() {
                        "logs" | "obj" | "temp" => {
                            continue;
                        }
                        _ => {}
                    }
                } else if relative.eq_ignore_ascii_case("packages/") {
                    // the package is excluded
                    if excluded_packages.contains(&lower_name) {
                        continue;
                    }
                }

                if backup {
                    // for backups, we exclude the library directory
                    if relative.starts_with_ascii_ignore("library") {
                        // some people use multiple library folder to speed up switching platforms,
                        // so we use starts_with way for matching

                        // It's inside a library directory, all directories will be ignored

                        // We won't skip Library directory directly
                        // since we want to keep LastSceneManagerSetup.txt as a exception
                        continue;
                    }
                }

                if lower_name.as_str() == ".git" {
                    // any .git folder should be ignored
                    continue;
                }

                (format!("{relative}{file_name}/"), true)
            } else {
                if backup {
                    // for backups, we exclude the library directory
                    if relative.starts_with_ascii_ignore("library") {
                        // some people use multiple library folder to speed up switching platforms,
                        // so we use starts_with way for matching

                        // It's inside a library directory, all files except for few files

                        if file_name.eq_ignore_ascii_case("LastSceneManagerSetup.txt") {
                            // `LastSceneManagerSetup.txt` will preserve the information which
                            // scene was opened last time.
                            //
                            // Many avatar project users doesn't understand they're editing scene,
                            // and they don't understand they can create another new scene,
                            // and can be opened from project window.
                            // Therefore, some user says that "I restored from backup, but avatars are
                            // go away from my project" even though they're opening another scene.
                            // Therefore, we decided to keep this file where possible.
                        } else {
                            continue;
                        }
                    }

                    if relative.is_empty() && file_name == BACKUP_METADATA_FILE_NAME {
                        // it would conflict with the metadata of the backup we are creating
                        continue;
                    }
                }
                (format!("{relative}{file_name}"), false)
            };

            entries.push((new_relative, entry, is_dir));
        }

        // release semaphore since directory traversal has finished.
        drop(semaphore_scope);

        let children = try_join_all(entries.into_iter().map({
            |(relative, entry, is_dir)| {
                let semaphore = semaphore.clone();
                async move {
                    if is_dir {
                        read_dir_to_tree(relative, entry.path, excluded_packages, backup, semaphore)
                            .await
                    } else {
                        Ok(FileSystemTree::new_file(relative, entry.path, entry.size))
                    }
                }
            }
        }))
        .await?;

        Ok(FileSystemTree::new_dir(
            relative, absolute, children, skipped,
        ))
    }

    let excluded_packages = if exclude_vpm {
        async fn get_packages(path: &Path) -> Option<Vec<String>> {
            let unity_project = UnityProject::load(DefaultProjectIo::new(path.into()))
                .await
                .ok()?;
            Some(
                unity_project
                    .locked_packages()
                    .map(|x| x.name().into())
                    .collect(),
            )
        }
        get_packages(&path_buf).await.unwrap_or_default()
    } else {
        vec![]
    };

    let semaphore = Arc::new(Semaphore::new(100));

    read_dir_to_tree(
        String::new(),
        path_buf,
        &excluded_packages,
        backup,
        semaphore,
    )
    .await
}

/// Whether nothing is lost if we skip the link, since Unity generates the contents again.
fn is_generated(relative: &str, name: &str, backup: bool) -> bool {
    let in_root =
        |names: &[&str]| relative.is_empty() && names.iter().any(|x| name.eq_ignore_ascii_case(x));
    in_root(&["logs", "obj", "temp"])
        || name.eq_ignore_ascii_case(".git")
        || backup
            && (relative.starts_with_ascii_ignore("library")
                || relative.is_empty() && name.starts_with_ascii_ignore("library"))
}

trait StrExt {
    fn starts_with_ascii_ignore(&self, pat: &str) -> bool;
}

impl StrExt for str {
    fn starts_with_ascii_ignore(&self, pat: &str) -> bool {
        let Some(heading) = self.get(..pat.len()) else {
            return false;
        };
        heading.eq_ignore_ascii_case(pat)
    }
}
