/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use crate::io;
use crate::io::SeekFrom;
use crate::io::{DefaultProjectIo, IoTrait};
use crate::utils::MapResultExt;
use async_zip::base::read1::seek::ZipArchiveReader;
use futures::prelude::*;
use log::trace;
use std::path::{Component, Path};

pub(crate) async fn extract_zip(
    zip_file: impl AsyncBufRead + AsyncSeek + Unpin,
    io: &DefaultProjectIo,
    dest_folder: &Path,
) -> io::Result<()> {
    extract_zip_with_progress(zip_file, io, dest_folder, |_| {}).await
}

/// The progress of [`extract_zip_with_progress`]
#[derive(Debug, Clone, Copy)]
pub struct ExtractProgress<'a> {
    /// The number of entries already extracted
    pub proceed: usize,
    /// The number of entries in the archive
    pub total: usize,
    /// The path of the last extracted entry
    pub last_proceed: &'a str,
    /// The size of the files already extracted
    pub extracted_bytes: u64,
    /// The size of all files in the archive, after decompression
    pub total_bytes: u64,
}

pub async fn extract_zip_with_progress(
    mut zip_file: impl AsyncBufRead + AsyncSeek + Unpin,
    io: &DefaultProjectIo,
    dest_folder: &Path,
    mut on_progress: impl FnMut(ExtractProgress<'_>),
) -> io::Result<()> {
    // extract zip file
    zip_file.seek(SeekFrom::Start(0)).await?;

    let mut zip_reader = ZipArchiveReader::open(zip_file).await.err_mapped()?;
    let total = zip_reader.cdrs().len();
    let total_bytes = (zip_reader.cdrs().iter())
        .filter_map(|cdr| cdr.uncompressed_size().ok())
        .sum();
    let mut extracted_bytes = 0;

    for i in 0..total {
        let mut entry = zip_reader.file(i).await.err_mapped()?;
        let cdr = entry.cdr().unwrap();
        let Some(filename) = cdr.insecure_file_name.as_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path in zip file is not utf8".to_string(),
            ));
        };
        let filename = fix_path_separator(filename).into_owned();
        if !is_complete_relative(filename.as_ref()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("directory traversal detected: {filename}"),
            ));
        }

        let path = dest_folder.join(&filename);
        if filename.ends_with('/') {
            // if it's directory, just create directory
            io.create_dir_all(path.as_ref()).await?;
        } else {
            io.create_dir_all(path.parent().unwrap()).await?;
            let mut dest_file = io.create(path.as_ref()).await?;
            extracted_bytes += io::copy(&mut entry, &mut dest_file).await?;
            dest_file.flush().await?;
        }

        on_progress(ExtractProgress {
            proceed: i + 1,
            total,
            last_proceed: &filename,
            extracted_bytes,
            total_bytes,
        });
    }

    Ok(())
}

fn fix_path_separator(p: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        // On windows Path struct accepts both '/' and '\' as separator so we don't need to convert separator
        std::borrow::Cow::Borrowed(p)
    } else if !p.contains('\\') {
        // If the path does not contain '\\' we don't need to replace path separators
        std::borrow::Cow::Borrowed(p)
    } else {
        // The path contains '\\', we should replace with '/'
        trace!("fixing '\\' with '/' in path {p:?}");
        std::borrow::Cow::Owned(p.replace('\\', "/"))
    }
}

fn is_complete_relative(path: &Path) -> bool {
    for x in path.components() {
        match x {
            Component::Prefix(_) => return false,
            Component::RootDir => return false,
            Component::ParentDir => return false,
            Component::CurDir => {}
            Component::Normal(_) => {}
        }
    }
    true
}
