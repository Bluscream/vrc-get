/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

use crate::state::*;

use futures::{AsyncRead, AsyncReadExt};
use stable_deref_trait::StableDeref;
use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tar::Header;
use yoke::{CloneableCart, Yoke, Yokeable};

pub(crate) fn home_dir() -> PathBuf {
    dirs_next::home_dir().expect("Failed to get home directory")
}

pub(crate) fn default_backup_path() -> String {
    let mut home = home_dir();
    home.extend(&["ALCOM", "Backups"]);
    home.to_string_lossy().into_owned()
}

pub(crate) fn project_backup_path<'env>(settings: &'env mut SettingMutRef<'_>) -> &'env str {
    if settings.project_backup_path().is_none() {
        settings.set_project_backup_path(&default_backup_path());
        settings.require_save();
    }

    settings.project_backup_path().unwrap()
}

pub(crate) fn default_default_project_path() -> String {
    let mut home = home_dir();
    home.extend(&["ALCOM", "Projects"]);
    home.to_string_lossy().into_owned()
}

pub(crate) fn default_project_path<'env>(settings: &'env mut SettingMutRef<'_>) -> &'env str {
    if settings.default_project_path().is_none() {
        settings.set_default_project_path(&default_default_project_path());
        settings.require_save();
    }

    settings.default_project_path().unwrap()
}

pub(crate) fn find_existing_parent_dir(path: &Path) -> Option<&Path> {
    let mut parent = path;
    loop {
        if std::fs::metadata(parent)
            .map(|x| x.is_dir())
            .unwrap_or(false)
        {
            return Some(parent);
        }

        parent = parent.parent()?
    }
}

pub(crate) fn find_existing_parent_dir_or_home(path: &Path) -> Cow<'_, Path> {
    find_existing_parent_dir(path)
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(home_dir()))
}

pub(crate) trait YokeExt<Y: for<'a> Yokeable<'a>, C> {
    fn try_map_project_async<'this, P, F, E, Fut>(
        &'this self,
        f: F,
    ) -> impl Future<Output = Result<Yoke<P, C>, E>>
    where
        P: for<'a> Yokeable<'a>,
        C: CloneableCart + StableDeref,
        Fut: Future<Output = Result<<P as Yokeable<'this>>::Output, E>>,
        <C as Deref>::Target: 'this,
        F: FnOnce(
            &'this <C as Deref>::Target,
            &'this <Y as Yokeable<'this>>::Output,
            PhantomData<&'this ()>,
        ) -> Fut;
}

impl<Y: for<'a> Yokeable<'a>, C> YokeExt<Y, C> for Yoke<Y, C> {
    /// ```rust,compile_fail
    /// # async fn test<Y: for<'a> Yokeable<'a>, C: CloneableCart + StableDeref>(yoke: Yoke<Y, C>) {
    /// let mut outer_arg = None;
    /// yoke.try_map_project_async::<u8, _, (), _>(|_, yokable, _| async move {
    ///     outer_arg = Some(yokable);
    ///     Ok(0)
    /// })
    /// .await;
    /// drop(yoke);
    /// outer_arg.unwrap(); // Errors!
    /// # }
    /// ```
    async fn try_map_project_async<'this, P, F, E, Fut>(&'this self, f: F) -> Result<Yoke<P, C>, E>
    where
        P: for<'a> Yokeable<'a>,
        C: CloneableCart + StableDeref,
        Fut: Future<Output = Result<<P as Yokeable<'this>>::Output, E>>,
        F: FnOnce(
            &'this <C as Deref>::Target,
            &'this <Y as Yokeable<'this>>::Output,
            PhantomData<&'this ()>,
        ) -> Fut,
    {
        let data = f(self.backing_cart(), self.get(), PhantomData).await?;

        unsafe {
            Ok(
                Yoke::new_always_owned(P::make(data))
                    .replace_cart(|()| self.backing_cart().clone()),
            )
        }
    }
}

pub struct TarArchive<R: ?Sized + AsyncRead + Unpin> {
    to_skip: u64,
    reader: R,
}

pub struct TarEntry<'a, R: AsyncRead + Unpin> {
    archive: &'a mut TarArchive<R>,
    remaining: u64,
    header: Header,
}

impl<R: AsyncRead + Unpin> TarArchive<R> {
    pub fn new(reader: R) -> Self
    where
        R: Sized,
    {
        Self { reader, to_skip: 0 }
    }

    pub async fn next_entry(&mut self) -> io::Result<Option<TarEntry<'_, R>>> {
        const BLOCK_SIZE: u64 = 512;
        let mut header = Header::new_old();
        // skip bytes
        while self.to_skip != 0 {
            let size = std::cmp::min(self.to_skip, BLOCK_SIZE) as usize;
            self.reader
                .read_exact(&mut header.as_mut_bytes()[..size])
                .await?;
            self.to_skip -= size as u64;
        }
        self.reader.read_exact(header.as_mut_bytes()).await?;
        if header.as_bytes().iter().all(|&b| b == 0) {
            // the header is all zeros; trailing header
            return Ok(None);
        }

        // Make sure the checksum is ok
        let sum = (header.as_bytes()[..148].iter())
            .chain(&header.as_bytes()[156..])
            .fold(0, |a, b| a + (*b as u32))
            + 8 * b' ' as u32;
        let cksum = header.cksum()?;
        if sum != cksum {
            return Err(io::Error::other("archive header checksum mismatch"));
        }

        let size = header.size()?;
        let to_skip = (size + BLOCK_SIZE - 1) & !(BLOCK_SIZE - 1);
        self.to_skip = to_skip;
        Ok(Some(TarEntry {
            archive: self,
            remaining: size,
            header,
        }))
    }
}

impl<R: AsyncRead + Unpin> TarEntry<'_, R> {
    pub fn header(&self) -> &Header {
        &self.header
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for TarEntry<'_, R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let buffer_size = std::cmp::min(buf.len() as u64, self.remaining) as usize;
        let size =
            ready!(Pin::new(&mut self.archive.reader).poll_read(cx, &mut buf[..buffer_size])?);
        self.remaining -= size as u64;
        self.archive.to_skip -= size as u64;
        Poll::Ready(Ok(size))
    }
}
