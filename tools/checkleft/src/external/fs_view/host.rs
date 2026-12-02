//! The WASI filesystem host a component check talks to.
//!
//! [`GuestWasi`] owns the WASI state of one component store and is the only
//! place a filesystem is preopened for a guest. [`FilteredFsView`] implements
//! the `wasi:filesystem` host interfaces on top of wasmtime's own
//! implementation:
//!
//! - With a [`RepoView`] attached, every call is answered from the view's index.
//!   Guest descriptors are mapped to index nodes, guest paths are resolved
//!   against the index, and only then is wasmtime's host asked to act — always
//!   relative to a root descriptor the guest never holds. Each stored path is
//!   walked one component at a time with no symlink following, so a directory
//!   swapped for a link after indexing cannot be used to reach a file outside
//!   the allowlist. Calls that would modify anything are refused outright.
//! - With no view attached (no preopens at all, or a materialised sandbox
//!   directory), calls pass straight through to wasmtime's host.
//!
//! The real checkout is preopened only by [`GuestWasi::with_repo_view`], which
//! attaches the view in the same step, and every component linker routes
//! `wasi:filesystem` through [`FilteredFsView`]. A store therefore cannot hold a
//! handle on the checkout without the filter in front of it.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use wasmtime::component::{HasData, Linker, Resource, ResourceTable};
use wasmtime_wasi::filesystem::{WasiFilesystemCtxView, WasiFilesystemView as _};
use wasmtime_wasi::p2::bindings::filesystem::preopens as wasi_preopens;
use wasmtime_wasi::p2::bindings::filesystem::types::ErrorCode;
use wasmtime_wasi::p2::bindings::sync::filesystem::types as wasi_fs;
use wasmtime_wasi::p2::bindings::sync::io::streams;
use wasmtime_wasi::p2::{FsError, FsResult};
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use super::{LookupError, ROOT, RepoView};

type Descriptor = wasi_fs::Descriptor;

/// wasmtime's WASI context and resource table, kept apart from the view so the
/// two can be borrowed at the same time.
struct WasiState {
    ctx: WasiCtx,
    table: ResourceTable,
}

impl WasiView for WasiState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}

/// WASI state for one component store: stdio, clocks, and — depending on the
/// constructor — no filesystem, a materialised sandbox directory, or a filtered
/// view of the checkout.
pub(in crate::external) struct GuestWasi {
    wasi: WasiState,
    view: Option<ViewSession>,
}

impl GuestWasi {
    /// No preopens: the guest has no filesystem at all.
    pub(in crate::external) fn without_filesystem() -> Self {
        Self {
            wasi: WasiState {
                ctx: WasiCtxBuilder::new().build(),
                table: ResourceTable::new(),
            },
            view: None,
        }
    }

    /// Preopen a materialised sandbox directory read-only at `"/"`. The
    /// directory holds exactly the allowlisted files, so no filtering applies.
    pub(in crate::external) fn with_sandbox_root(sandbox_root: &Path) -> Result<Self> {
        Ok(Self {
            wasi: read_only_root(sandbox_root)?,
            view: None,
        })
    }

    /// Preopen the checkout read-only at `"/"`, visible only through `view`.
    pub(in crate::external) fn with_repo_view(view: RepoView) -> Result<Self> {
        let mut wasi = read_only_root(view.root_dir())?;
        // Take a root descriptor of our own. The guest is handed separate ones
        // by `get_directories`; this one is never exposed, so no guest call can
        // close it or use it as the base of a lookup.
        let preopens = wasi_preopens::Host::get_directories(&mut wasi.filesystem())
            .map_err(anyhow::Error::from)
            .context("failed to open the checkout root for the check filesystem")?;
        let [(host_root, _)] = preopens.as_slice() else {
            bail!("expected exactly one preopened directory, found {}", preopens.len());
        };
        Ok(Self {
            view: Some(ViewSession {
                view,
                host_root: host_root.rep(),
                descriptors: HashMap::new(),
                streams: HashMap::new(),
                next_stream: 0,
            }),
            wasi,
        })
    }

    pub(in crate::external) fn ctx(&mut self) -> WasiCtxView<'_> {
        self.wasi.ctx()
    }

    /// The filesystem host for this store. Every component linker binds
    /// `wasi:filesystem` to this accessor.
    pub(in crate::external) fn filesystem(&mut self) -> FilteredFsView<'_> {
        FilteredFsView {
            host: self.wasi.filesystem(),
            session: self.view.as_mut(),
        }
    }

    /// wasmtime's own filesystem host with no filter in front of it, for tests
    /// that show the read-only preopen refuses writes independently.
    #[cfg(test)]
    pub(super) fn unfiltered_filesystem(&mut self) -> WasiFilesystemCtxView<'_> {
        self.wasi.filesystem()
    }

    /// A borrowed handle on the private checkout root descriptor.
    #[cfg(test)]
    pub(super) fn host_root(&self) -> Option<Resource<Descriptor>> {
        self.view.as_ref().map(ViewSession::host_root)
    }
}

fn read_only_root(root: &Path) -> Result<WasiState> {
    let mut builder = WasiCtxBuilder::new();
    builder.preopened_dir(root, "/", DirPerms::READ, FilePerms::READ)?;
    Ok(WasiState {
        ctx: builder.build(),
        table: ResourceTable::new(),
    })
}

/// Per-store bookkeeping for a [`RepoView`].
struct ViewSession {
    view: RepoView,
    /// Resource-table index of the root descriptor only the host uses.
    host_root: u32,
    /// Descriptors the guest holds, by resource-table index → the view node each
    /// one names. A descriptor that is not in this map did not come from the
    /// view and is refused.
    descriptors: HashMap<u32, u32>,
    /// Open directory listings, served from the index rather than the host
    /// directory.
    streams: HashMap<u32, std::vec::IntoIter<wasi_fs::DirectoryEntry>>,
    next_stream: u32,
}

impl ViewSession {
    fn node(&self, fd: &Resource<Descriptor>) -> FsResult<u32> {
        self.descriptors
            .get(&fd.rep())
            .copied()
            .ok_or_else(|| ErrorCode::BadDescriptor.into())
    }

    /// The view node that `path` names relative to the directory `fd`.
    fn resolve(&self, fd: &Resource<Descriptor>, path: &str) -> FsResult<u32> {
        let base = self.node(fd)?;
        self.view.lookup(base, path).map_err(|err| {
            match err {
                LookupError::NoEntry => ErrorCode::NoEntry,
                LookupError::NotDirectory => ErrorCode::NotDirectory,
                LookupError::NotPermitted => ErrorCode::NotPermitted,
            }
            .into()
        })
    }

    fn host_root(&self) -> Resource<Descriptor> {
        Resource::new_borrow(self.host_root)
    }

    fn host_path(&self, node: u32) -> String {
        self.view.host_path(node).to_owned()
    }
}

/// `HasData` marker binding the `wasi:filesystem` interfaces to
/// [`FilteredFsView`].
struct FilteredFs;

impl HasData for FilteredFs {
    type Data<'a> = FilteredFsView<'a>;
}

/// The `wasi:filesystem` host for one call: wasmtime's implementation, plus the
/// view that decides what it may be asked.
pub(in crate::external) struct FilteredFsView<'a> {
    host: WasiFilesystemCtxView<'a>,
    session: Option<&'a mut ViewSession>,
}

/// Route `wasi:filesystem/types` and `wasi:filesystem/preopens` in `linker`
/// through [`FilteredFsView`], replacing the unfiltered definitions that
/// `wasmtime_wasi::p2::add_to_linker_sync` installed.
pub(in crate::external) fn shadow_wasi_filesystem<T: Send + 'static>(
    linker: &mut Linker<T>,
    filesystem: fn(&mut T) -> FilteredFsView<'_>,
) -> wasmtime::Result<()> {
    linker.allow_shadowing(true);
    let shadowed = wasi_fs::add_to_linker::<T, FilteredFs>(linker, filesystem)
        .and_then(|()| wasi_preopens::add_to_linker::<T, FilteredFs>(linker, filesystem));
    linker.allow_shadowing(false);
    shadowed
}

impl FilteredFsView<'_> {
    /// Refuse a call that would modify the filesystem when it targets the
    /// checkout. A materialised sandbox relies on wasmtime's own read-only
    /// preopen.
    fn deny_mutation(&self) -> FsResult<()> {
        if self.session.is_some() {
            return Err(ErrorCode::NotPermitted.into());
        }
        Ok(())
    }

    /// Refuse a descriptor the view did not hand out.
    fn check_descriptor(&self, fd: &Resource<Descriptor>) -> FsResult<()> {
        if let Some(session) = &self.session {
            session.node(fd)?;
        }
        Ok(())
    }
}

/// Walk `host_path` from `root` one component at a time, never following a
/// symlink. `last` receives the parent directory and the final component, or
/// `root` and the whole path when there is only one component.
fn with_unfollowed_host_path<T>(
    host: &mut WasiFilesystemCtxView<'_>,
    root: Resource<Descriptor>,
    host_path: &str,
    last: impl FnOnce(&mut WasiFilesystemCtxView<'_>, Resource<Descriptor>, String) -> FsResult<T>,
) -> FsResult<T> {
    let Some((parent_path, name)) = host_path.rsplit_once('/') else {
        return last(host, root, host_path.to_owned());
    };

    let mut intermediates = Vec::new();
    let mut dir = root;
    for component in parent_path.split('/') {
        match wasi_fs::HostDescriptor::open_at(
            host,
            dir,
            wasi_fs::PathFlags::empty(),
            component.to_owned(),
            wasi_fs::OpenFlags::DIRECTORY,
            wasi_fs::DescriptorFlags::READ,
        ) {
            Ok(opened) => {
                dir = Resource::new_borrow(opened.rep());
                intermediates.push(opened);
            }
            Err(err) => {
                close_descriptors(host, intermediates);
                return Err(err);
            }
        }
    }

    let result = last(host, dir, name.to_owned());
    close_descriptors(host, intermediates);
    result
}

fn close_descriptors(host: &mut WasiFilesystemCtxView<'_>, fds: Vec<Resource<Descriptor>>) {
    for fd in fds {
        let _ = wasi_fs::HostDescriptor::drop(host, fd);
    }
}

impl wasi_preopens::Host for FilteredFsView<'_> {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<Descriptor>, String)>> {
        let directories = wasi_preopens::Host::get_directories(&mut self.host)?;
        if let Some(session) = self.session.as_deref_mut() {
            // The checkout root is the only preopen of a store with a view.
            for (fd, _) in &directories {
                session.descriptors.insert(fd.rep(), ROOT);
            }
        }
        Ok(directories)
    }
}

impl wasi_fs::Host for FilteredFsView<'_> {
    fn convert_error_code(&mut self, err: FsError) -> wasmtime::Result<wasi_fs::ErrorCode> {
        wasi_fs::Host::convert_error_code(&mut self.host, err)
    }

    fn filesystem_error_code(&mut self, err: Resource<streams::Error>) -> wasmtime::Result<Option<wasi_fs::ErrorCode>> {
        wasi_fs::Host::filesystem_error_code(&mut self.host, err)
    }
}

impl wasi_fs::HostDescriptor for FilteredFsView<'_> {
    // --- Path-based reads: resolved against the view, then served by the host
    // --- relative to the private root, walking each stored path without
    // --- following a symlink in any component.

    fn open_at(
        &mut self,
        fd: Resource<Descriptor>,
        path_flags: wasi_fs::PathFlags,
        path: String,
        open_flags: wasi_fs::OpenFlags,
        flags: wasi_fs::DescriptorFlags,
    ) -> FsResult<Resource<Descriptor>> {
        let Some(session) = self.session.as_deref_mut() else {
            return wasi_fs::HostDescriptor::open_at(&mut self.host, fd, path_flags, path, open_flags, flags);
        };
        session.node(&fd)?;
        if open_flags.intersects(wasi_fs::OpenFlags::CREATE | wasi_fs::OpenFlags::TRUNCATE)
            || flags.contains(wasi_fs::DescriptorFlags::WRITE)
        {
            return Err(ErrorCode::NotPermitted.into());
        }
        let node = session.resolve(&fd, &path)?;
        let host_path = session.host_path(node);
        let root = session.host_root();
        let opened = with_unfollowed_host_path(&mut self.host, root, &host_path, |host, dir, name| {
            wasi_fs::HostDescriptor::open_at(host, dir, wasi_fs::PathFlags::empty(), name, open_flags, flags)
        })?;
        session.descriptors.insert(opened.rep(), node);
        Ok(opened)
    }

    fn stat_at(
        &mut self,
        fd: Resource<Descriptor>,
        path_flags: wasi_fs::PathFlags,
        path: String,
    ) -> FsResult<wasi_fs::DescriptorStat> {
        let Some(session) = self.session.as_deref() else {
            return wasi_fs::HostDescriptor::stat_at(&mut self.host, fd, path_flags, path);
        };
        let node = session.resolve(&fd, &path)?;
        let host_path = session.host_path(node);
        let root = session.host_root();
        with_unfollowed_host_path(&mut self.host, root, &host_path, |host, dir, name| {
            wasi_fs::HostDescriptor::stat_at(host, dir, wasi_fs::PathFlags::empty(), name)
        })
    }

    fn metadata_hash_at(
        &mut self,
        fd: Resource<Descriptor>,
        path_flags: wasi_fs::PathFlags,
        path: String,
    ) -> FsResult<wasi_fs::MetadataHashValue> {
        let Some(session) = self.session.as_deref() else {
            return wasi_fs::HostDescriptor::metadata_hash_at(&mut self.host, fd, path_flags, path);
        };
        let node = session.resolve(&fd, &path)?;
        let host_path = session.host_path(node);
        let root = session.host_root();
        with_unfollowed_host_path(&mut self.host, root, &host_path, |host, dir, name| {
            wasi_fs::HostDescriptor::metadata_hash_at(host, dir, wasi_fs::PathFlags::empty(), name)
        })
    }

    fn readlink_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<String> {
        let Some(session) = self.session.as_deref() else {
            return wasi_fs::HostDescriptor::readlink_at(&mut self.host, fd, path);
        };
        // A view holds directories and files only: a symlink in the checkout is
        // exposed as the file it resolves to, so nothing visible is a link.
        session.resolve(&fd, &path)?;
        Err(ErrorCode::Invalid.into())
    }

    fn read_directory(&mut self, fd: Resource<Descriptor>) -> FsResult<Resource<wasi_fs::DirectoryEntryStream>> {
        let Some(session) = self.session.as_deref_mut() else {
            return wasi_fs::HostDescriptor::read_directory(&mut self.host, fd);
        };
        // The host directory may hold files outside the allowlist, so a listing
        // is built from the index and never read from disk.
        let node = session.node(&fd)?;
        let entries: Vec<wasi_fs::DirectoryEntry> = session
            .view
            .entries(node)
            .ok_or(ErrorCode::NotDirectory)?
            .into_iter()
            .map(|(name, type_)| wasi_fs::DirectoryEntry { type_, name })
            .collect();
        let mut id = session.next_stream;
        while session.streams.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        session.next_stream = id.wrapping_add(1);
        session.streams.insert(id, entries.into_iter());
        Ok(Resource::new_own(id))
    }

    // --- Descriptor-based reads: allowed on descriptors the view handed out.

    fn read(
        &mut self,
        fd: Resource<Descriptor>,
        len: wasi_fs::Filesize,
        offset: wasi_fs::Filesize,
    ) -> FsResult<(Vec<u8>, bool)> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::read(&mut self.host, fd, len, offset)
    }

    fn read_via_stream(
        &mut self,
        fd: Resource<Descriptor>,
        offset: wasi_fs::Filesize,
    ) -> FsResult<Resource<streams::InputStream>> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::read_via_stream(&mut self.host, fd, offset)
    }

    fn stat(&mut self, fd: Resource<Descriptor>) -> FsResult<wasi_fs::DescriptorStat> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::stat(&mut self.host, fd)
    }

    fn get_flags(&mut self, fd: Resource<Descriptor>) -> FsResult<wasi_fs::DescriptorFlags> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::get_flags(&mut self.host, fd)
    }

    fn get_type(&mut self, fd: Resource<Descriptor>) -> FsResult<wasi_fs::DescriptorType> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::get_type(&mut self.host, fd)
    }

    fn metadata_hash(&mut self, fd: Resource<Descriptor>) -> FsResult<wasi_fs::MetadataHashValue> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::metadata_hash(&mut self.host, fd)
    }

    fn advise(
        &mut self,
        fd: Resource<Descriptor>,
        offset: wasi_fs::Filesize,
        len: wasi_fs::Filesize,
        advice: wasi_fs::Advice,
    ) -> FsResult<()> {
        self.check_descriptor(&fd)?;
        wasi_fs::HostDescriptor::advise(&mut self.host, fd, offset, len, advice)
    }

    fn is_same_object(&mut self, a: Resource<Descriptor>, b: Resource<Descriptor>) -> wasmtime::Result<bool> {
        if self.check_descriptor(&a).is_err() || self.check_descriptor(&b).is_err() {
            return Ok(false);
        }
        wasi_fs::HostDescriptor::is_same_object(&mut self.host, a, b)
    }

    // A view never has anything of the guest's to flush, and a flush of a
    // checkout file must not be something a guest can force.

    fn sync(&mut self, fd: Resource<Descriptor>) -> FsResult<()> {
        if self.session.is_some() {
            return self.check_descriptor(&fd);
        }
        wasi_fs::HostDescriptor::sync(&mut self.host, fd)
    }

    fn sync_data(&mut self, fd: Resource<Descriptor>) -> FsResult<()> {
        if self.session.is_some() {
            return self.check_descriptor(&fd);
        }
        wasi_fs::HostDescriptor::sync_data(&mut self.host, fd)
    }

    fn drop(&mut self, fd: Resource<Descriptor>) -> wasmtime::Result<()> {
        if let Some(session) = self.session.as_deref_mut() {
            session.descriptors.remove(&fd.rep());
        }
        wasi_fs::HostDescriptor::drop(&mut self.host, fd)
    }

    // --- Mutations: refused before they reach the host filesystem.

    fn write(
        &mut self,
        fd: Resource<Descriptor>,
        buffer: Vec<u8>,
        offset: wasi_fs::Filesize,
    ) -> FsResult<wasi_fs::Filesize> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::write(&mut self.host, fd, buffer, offset)
    }

    fn write_via_stream(
        &mut self,
        fd: Resource<Descriptor>,
        offset: wasi_fs::Filesize,
    ) -> FsResult<Resource<streams::OutputStream>> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::write_via_stream(&mut self.host, fd, offset)
    }

    fn append_via_stream(&mut self, fd: Resource<Descriptor>) -> FsResult<Resource<streams::OutputStream>> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::append_via_stream(&mut self.host, fd)
    }

    fn set_size(&mut self, fd: Resource<Descriptor>, size: wasi_fs::Filesize) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::set_size(&mut self.host, fd, size)
    }

    fn set_times(
        &mut self,
        fd: Resource<Descriptor>,
        data_access_timestamp: wasi_fs::NewTimestamp,
        data_modification_timestamp: wasi_fs::NewTimestamp,
    ) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::set_times(&mut self.host, fd, data_access_timestamp, data_modification_timestamp)
    }

    fn set_times_at(
        &mut self,
        fd: Resource<Descriptor>,
        path_flags: wasi_fs::PathFlags,
        path: String,
        data_access_timestamp: wasi_fs::NewTimestamp,
        data_modification_timestamp: wasi_fs::NewTimestamp,
    ) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::set_times_at(
            &mut self.host,
            fd,
            path_flags,
            path,
            data_access_timestamp,
            data_modification_timestamp,
        )
    }

    fn create_directory_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::create_directory_at(&mut self.host, fd, path)
    }

    fn link_at(
        &mut self,
        fd: Resource<Descriptor>,
        old_path_flags: wasi_fs::PathFlags,
        old_path: String,
        new_descriptor: Resource<Descriptor>,
        new_path: String,
    ) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::link_at(&mut self.host, fd, old_path_flags, old_path, new_descriptor, new_path)
    }

    fn remove_directory_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::remove_directory_at(&mut self.host, fd, path)
    }

    fn rename_at(
        &mut self,
        fd: Resource<Descriptor>,
        old_path: String,
        new_fd: Resource<Descriptor>,
        new_path: String,
    ) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::rename_at(&mut self.host, fd, old_path, new_fd, new_path)
    }

    fn symlink_at(&mut self, fd: Resource<Descriptor>, old_path: String, new_path: String) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::symlink_at(&mut self.host, fd, old_path, new_path)
    }

    fn unlink_file_at(&mut self, fd: Resource<Descriptor>, path: String) -> FsResult<()> {
        self.deny_mutation()?;
        wasi_fs::HostDescriptor::unlink_file_at(&mut self.host, fd, path)
    }
}

impl wasi_fs::HostDirectoryEntryStream for FilteredFsView<'_> {
    fn read_directory_entry(
        &mut self,
        stream: Resource<wasi_fs::DirectoryEntryStream>,
    ) -> FsResult<Option<wasi_fs::DirectoryEntry>> {
        let Some(session) = self.session.as_deref_mut() else {
            return wasi_fs::HostDirectoryEntryStream::read_directory_entry(&mut self.host, stream);
        };
        let entries = session.streams.get_mut(&stream.rep()).ok_or(ErrorCode::BadDescriptor)?;
        Ok(entries.next())
    }

    fn drop(&mut self, stream: Resource<wasi_fs::DirectoryEntryStream>) -> wasmtime::Result<()> {
        let Some(session) = self.session.as_deref_mut() else {
            return wasi_fs::HostDirectoryEntryStream::drop(&mut self.host, stream);
        };
        session.streams.remove(&stream.rep());
        Ok(())
    }
}
