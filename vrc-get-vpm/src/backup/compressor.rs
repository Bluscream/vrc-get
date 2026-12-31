/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use super::{BackupProgress, FileSystemTree, format_bytes};
use crate::io;
use crate::utils::MapResultExt;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, DeflateOption, ZipEntryBuilder};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::fs::File;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::compat::Compat;

pub(super) type OnProgress = Arc<dyn Fn(BackupProgress) + Send + Sync>;

struct CompressedData {
    bytes: Vec<u8>,
    crc32: u32,
    uncompressed_size: u64,
    _permit: Option<OwnedSemaphorePermit>,
}

struct WriteMessage {
    index: usize,
    relative_path: String,
    data: Option<CompressedData>,
}

impl WriteMessage {
    fn new(index: usize, relative_path: String, data: Option<CompressedData>) -> Self {
        Self {
            index,
            relative_path,
            data,
        }
    }
}

struct WriteState {
    zip: Option<ZipFileWriter<Compat<File>>>,
    compression: Compression,
    deflate_option: DeflateOption,
    next_write_idx: usize,
    pending: BTreeMap<usize, (String, Option<CompressedData>)>,
    rx: tokio::sync::mpsc::UnboundedReceiver<WriteMessage>,
    on_progress: OnProgress,
    total_files: usize,
    proceed: Arc<AtomicUsize>,
    total_bytes: u64,
    written_uncompressed: u64,
    written_compressed: u64,
    start_time: std::time::Instant,
    last_emit: std::time::Instant,
}

impl WriteState {
    async fn run(mut self) -> Result<(), io::Error> {
        while let Some(msg) = self.rx.recv().await {
            self.submit(msg.index, msg.relative_path, msg.data).await?;
        }
        self.finish().await
    }

    fn emit_writing_progress(&mut self) {
        self.last_emit = std::time::Instant::now();
        let elapsed = self.start_time.elapsed().as_secs_f64();
        let bytes_per_sec = if elapsed > 0.05 {
            (self.written_compressed as f64 / elapsed) as u64
        } else {
            0
        };

        let current_proceed = self.proceed.load(Ordering::Relaxed);
        let written_unc = self.written_uncompressed.min(self.total_bytes);

        let last_proceed = if self.total_bytes > 0 {
            format!(
                "Writing backup archive ({} / {}) [{}/s]",
                format_bytes(written_unc),
                format_bytes(self.total_bytes),
                format_bytes(bytes_per_sec)
            )
        } else {
            format!(
                "Writing backup archive ({}) [{}/s]",
                format_bytes(written_unc),
                format_bytes(bytes_per_sec)
            )
        };

        (self.on_progress)(BackupProgress {
            total: self.total_files,
            proceed: current_proceed,
            last_proceed,
            written_bytes: written_unc,
            total_bytes: self.total_bytes,
            bytes_per_sec,
        });
    }

    async fn submit(
        &mut self,
        idx: usize,
        relative_path: String,
        data: Option<CompressedData>,
    ) -> Result<(), io::Error> {
        self.pending.insert(idx, (relative_path, data));

        while let Some((name, entry_data)) = self.pending.remove(&self.next_write_idx) {
            if let Some(zip) = self.zip.as_mut() {
                match entry_data {
                    None => {
                        let entry = ZipEntryBuilder::new(name.into(), self.compression)
                            .deflate_option(self.deflate_option);
                        zip.write_entry_whole(entry.build(), b"")
                            .await
                            .err_mapped()?;
                    }
                    Some(cd) => {
                        let bytes_len = cd.bytes.len() as u64;
                        let uncompressed_size = cd.uncompressed_size;
                        let entry = ZipEntryBuilder::new(name.into(), self.compression)
                            .deflate_option(self.deflate_option)
                            .crc32(cd.crc32)
                            .uncompressed_size(cd.uncompressed_size);
                        zip.write_entry_whole_precompressed(entry.build(), &cd.bytes)
                            .await
                            .err_mapped()?;

                        self.written_uncompressed += uncompressed_size;
                        self.written_compressed += bytes_len;
                    }
                }
            }
            self.next_write_idx += 1;
        }

        if self.last_emit.elapsed().as_millis() >= 150 {
            self.emit_writing_progress();
        }

        Ok(())
    }

    async fn finish(&mut self) -> Result<(), io::Error> {
        self.emit_writing_progress();
        if let Some(zip) = self.zip.take() {
            zip.close().await.err_mapped()?;
        }
        self.written_uncompressed = self.total_bytes;
        self.emit_writing_progress();
        Ok(())
    }
}

/// Compresses the files in `tree` to the archive `file`, following `first_entry` that is already in memory.
pub(super) async fn parallel_compress_zip(
    first_entry: (&str, &[u8]),
    tree: FileSystemTree,
    file: File,
    compression: Compression,
    deflate_option: DeflateOption,
    on_progress: OnProgress,
) -> Result<(), io::Error> {
    let total = tree.count_all();

    // From the listing of the directories. Asking for each file here took minutes on slow drives,
    // without any progress shown.
    let total_bytes = tree.total_size();

    on_progress(BackupProgress {
        total,
        proceed: 0,
        last_proceed: "Collecting files".to_string(),
        written_bytes: 0,
        total_bytes,
        bytes_per_sec: 0,
    });

    let mut writer = ZipFileWriter::with_tokio(file);
    let (name, data) = first_entry;
    writer
        .write_entry_whole(
            ZipEntryBuilder::new(name.into(), compression).deflate_option(deflate_option),
            data,
        )
        .await
        .err_mapped()?;

    let proceed = Arc::new(AtomicUsize::new(0));

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let available_ram = {
        let free_memory = sysinfo::System::new()
            .map(|mut sys| {
                sys.refresh_memory();
                sys.free_memory()
            })
            // AFAIK and As of writing, this never fails
            .unwrap_or(100_000_000); // 100Mb

        // Since the maximum capacity of the semaphore is u32::MAX, it can only handle up to 4GB.
        // To circumvent this, we will use 1 permit for every 10 bytes, allowing for a capacity of up to 40GB.
        let available_ram: u32 = ((free_memory as f64 / 10.0 * 0.8) as u32) // 80% of free memory
            .max(1);

        log::info!(
            "Using {:.2} GB soft memory limit for compression",
            (available_ram as f64) * 10.0 / 1024.0 / 1024.0 / 1024.0
        );

        available_ram
    };

    let thread_semaphore = Arc::new(Semaphore::new(threads));
    let ram_semaphore = Arc::new(Semaphore::new(available_ram as usize));

    let (sender, rx) = tokio::sync::mpsc::unbounded_channel();
    let write_state = WriteState {
        zip: Some(writer),
        compression,
        deflate_option,
        next_write_idx: 0,
        pending: BTreeMap::new(),
        rx,
        on_progress: on_progress.clone(),
        total_files: total,
        proceed: proceed.clone(),
        total_bytes,
        written_uncompressed: 0,
        written_compressed: 0,
        start_time: std::time::Instant::now(),
        last_emit: std::time::Instant::now(),
    };

    let merge_task = tokio::spawn(write_state.run());

    let mut handles = vec![];

    for (idx, entry) in tree.recursive().enumerate() {
        if entry.is_dir() {
            let relative_path = entry.relative_path().to_string();
            let _ = sender.send(WriteMessage::new(idx, relative_path.clone(), None));
            let p = proceed.fetch_add(1, Ordering::Relaxed) + 1;
            on_progress(BackupProgress {
                total,
                proceed: p,
                last_proceed: relative_path,
                written_bytes: 0,
                total_bytes,
                bytes_per_sec: 0,
            });
        } else {
            let relative_path = entry.relative_path().to_string();
            let absolute_path = entry.absolute_path().to_path_buf();
            let file_size = entry.size();

            // Permit size is calculated as the number of 10-byte chunks, plus 1 for the remainder.
            // Since memory usage limiting is a soft limit, if the file size exceeds
            // the maximum capacity of the semaphore, fall back to acquiring that maximum capacity.
            let ram_permit_size = ((file_size as f64 / 10.0) as u32)
                .saturating_add(1)
                .min(available_ram);

            let thread_permit = thread_semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(io::Error::other)?;
            let mut ram_permit = ram_semaphore
                .clone()
                .acquire_many_owned(ram_permit_size)
                .await
                .map_err(io::Error::other)?;

            let sender = sender.clone();
            let on_progress = on_progress.clone();
            let proceed = proceed.clone();

            let handle: tokio::task::JoinHandle<Result<(), io::Error>> =
                tokio::task::spawn(async move {
                    let (compressed_bytes, crc32, uncompressed_size) = {
                        let raw_data = tokio::fs::read(&absolute_path).await?;
                        let crc32 = async_zip::base::write::crc32(&raw_data);
                        let uncompressed_size = raw_data.len() as u64;

                        let bytes = match compression {
                            Compression::Stored => raw_data,
                            _ => {
                                async_zip::base::write::compress(
                                    &ZipEntryBuilder::new(
                                        relative_path.clone().into(),
                                        compression,
                                    )
                                    .deflate_option(deflate_option)
                                    .build(),
                                    &raw_data,
                                )
                                .await
                            }
                        };

                        (bytes, crc32, uncompressed_size)
                    };

                    drop(thread_permit);

                    // split semaphore and release unused permits
                    let remain_permit =
                        if let Some(new_permits) = ram_permit.split(compressed_bytes.len()) {
                            drop(ram_permit);
                            new_permits
                        } else {
                            // split() returns None if the compressed size exceeds available permits.
                            // This happens when a file is larger than the semaphore's max capacity,
                            // which is allowed as a soft limit at enqueue time. Keep all permits as-is
                            // rather than acquiring new ones, since doing so could deadlock.
                            ram_permit
                        };

                    let compressed_data = CompressedData {
                        bytes: compressed_bytes,
                        crc32,
                        uncompressed_size,
                        _permit: Some(remain_permit),
                    };

                    let _ = sender.send(WriteMessage::new(
                        idx,
                        relative_path.clone(),
                        Some(compressed_data),
                    ));

                    let p = proceed.fetch_add(1, Ordering::Relaxed) + 1;
                    on_progress(BackupProgress {
                        total,
                        proceed: p,
                        last_proceed: relative_path,
                        written_bytes: 0,
                        total_bytes,
                        bytes_per_sec: 0,
                    });

                    Ok(())
                });

            handles.push(handle);
        }
    }

    drop(sender);

    for handle in handles {
        handle.await??;
    }

    merge_task.await??;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::collect_notable_project_files_tree;
    use std::sync::Mutex;

    // The total size must be known without accessing the files one by one,
    // which left the progress dialog without any progress for minutes.
    #[tokio::test]
    async fn reports_progress_before_accessing_any_file() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("Project");
        std::fs::create_dir_all(project.join("Assets/Nested")).unwrap();
        std::fs::write(project.join("Assets/a.txt"), "12345").unwrap();
        std::fs::write(project.join("Assets/Nested/b.txt"), "1234567").unwrap();
        let tree = collect_notable_project_files_tree(project.clone(), false, true)
            .await
            .unwrap();
        // From now on, every access to a file fails.
        std::fs::remove_dir_all(&project).unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let result = parallel_compress_zip(
            ("metadata.json", b"{}"),
            tree,
            std::fs::File::create_new(temp.path().join("backup.zip"))
                .unwrap()
                .into(),
            Compression::Deflate,
            DeflateOption::Other(1),
            Arc::new(move |progress| events_clone.lock().unwrap().push(progress)),
        )
        .await;

        assert!(result.is_err(), "the files are gone");
        let events = events.lock().unwrap();
        let first = events.first().expect("no progress reported");
        assert_eq!((first.proceed, first.total), (0, 4));
        assert_eq!(first.total_bytes, 12);
        // The directories are reported without waiting for files as well.
        assert!(events.iter().any(|progress| progress.proceed > 0));
    }
}
