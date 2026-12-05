use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mcpfs_ioctl::windows::{ControlError, OpenControl};
use mcpfs_ioctl::{ByteBudget, ProtocolError};
use mcpfs_vfs::{Attr, FileKind, FsError, InodeKind, ROOT, Vfs};
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, watch};
use windows::Win32::Foundation::{
    NTSTATUS, STATUS_BUFFER_TOO_SMALL, STATUS_CANCELLED, STATUS_DEVICE_BUSY, STATUS_DISK_FULL,
    STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY, STATUS_FILE_TOO_LARGE,
    STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_HANDLE, STATUS_INVALID_PARAMETER,
    STATUS_IO_DEVICE_ERROR, STATUS_MEDIA_WRITE_PROTECTED, STATUS_NONEXISTENT_EA_ENTRY,
    STATUS_NOT_A_DIRECTORY, STATUS_NOT_A_REPARSE_POINT, STATUS_OBJECT_NAME_NOT_FOUND,
    STATUS_OBJECT_PATH_NOT_FOUND, STATUS_TOO_MANY_OPENED_FILES,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_EXECUTE, FILE_READ_DATA, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC,
    WRITE_OWNER,
};
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_SYMLINK;
use winfsp::filesystem::{
    DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, ModificationDescriptor,
    OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::host::VolumeParams;
use winfsp::{FspError, Result, U16CStr};

use crate::mount::Shutdown;

pub const DISPATCHER_THREADS: u32 = 16;
const RESOURCE_SLOTS: usize = 6;
const WAIT_SLOTS: usize = 6;
const PARSE_SLOTS: usize = 4;
const _: () = assert!(RESOURCE_SLOTS + WAIT_SLOTS < DISPATCHER_THREADS as usize);
const CONTROL_BYTES: usize = 64 * 1024 * 1024;
const SECTOR_SIZE: u16 = 512;
const SECTORS_PER_UNIT: u16 = 8;
const ALLOCATION_UNIT: u64 = SECTOR_SIZE as u64 * SECTORS_PER_UNIT as u64;
const FILE_DIRECTORY_FILE: u32 = 0x0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0040;
const FILE_DELETE_ON_CLOSE: u32 = 0x1000;
const WRITE_ACCESS: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_ATTRIBUTES
    | FILE_WRITE_EA
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER;

pub fn volume_params() -> VolumeParams {
    let mut params = VolumeParams::new();
    params
        .filesystem_name("MCPMOUNT")
        .read_only_volume(true)
        .case_sensitive_search(false)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(true)
        .post_cleanup_when_modified_only(false)
        .reparse_points(true)
        .device_control(true)
        .sector_size(SECTOR_SIZE)
        .sectors_per_allocation_unit(SECTORS_PER_UNIT)
        .max_component_length(255)
        .file_info_timeout(0);
    params
}

pub struct OpenFile {
    ino: u64,
    fh: Option<u64>,
    control: Option<Arc<OpenControl>>,
}

#[derive(Default)]
pub struct Controls {
    state: Mutex<ControlState>,
    closed: Condvar,
}

#[derive(Default)]
struct ControlState {
    stopping: bool,
    handles: HashMap<u64, Weak<OpenControl>>,
}

impl Controls {
    fn insert(&self, fh: u64, control: &Arc<OpenControl>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.stopping {
            return Err(STATUS_CANCELLED.into());
        }
        state.handles.insert(fh, Arc::downgrade(control));
        Ok(())
    }

    fn remove(&self, fh: u64) {
        if self.state.lock().unwrap().handles.remove(&fh).is_some() {
            self.closed.notify_all();
        }
    }

    pub fn drain(&self, timeout: Duration) {
        let mut state = self.state.lock().unwrap();
        state.stopping = true;
        for control in state.handles.values().filter_map(Weak::upgrade) {
            control.close();
        }
        drop(
            self.closed
                .wait_timeout_while(state, timeout, |state| !state.handles.is_empty())
                .unwrap(),
        );
    }
}

pub struct Mount {
    vfs: Arc<Vfs>,
    runtime: Handle,
    security: Vec<u8>,
    open_slots: Semaphore,
    wait_slots: Arc<Semaphore>,
    parse_slots: Arc<Semaphore>,
    budget: ByteBudget,
    closing: watch::Receiver<bool>,
    shutdown: &'static Shutdown,
    controls: Arc<Controls>,
    shim_link: Vec<u8>,
}

impl Mount {
    pub fn new(
        vfs: Arc<Vfs>,
        runtime: Handle,
        security: Vec<u8>,
        closing: watch::Receiver<bool>,
        shutdown: &'static Shutdown,
        controls: Arc<Controls>,
        shim_link: Vec<u8>,
    ) -> Self {
        Self {
            vfs,
            runtime,
            security,
            open_slots: Semaphore::new(RESOURCE_SLOTS),
            wait_slots: Arc::new(Semaphore::new(WAIT_SLOTS)),
            parse_slots: Arc::new(Semaphore::new(PARSE_SLOTS)),
            budget: ByteBudget::with_byte_limit(CONTROL_BYTES),
            closing,
            shutdown,
            controls,
            shim_link,
        }
    }

    fn resolve(&self, name: &U16CStr, mut published: impl FnMut(&str)) -> Result<u64> {
        let name = name.to_string().map_err(|_| STATUS_OBJECT_NAME_NOT_FOUND)?;
        let path = name
            .strip_prefix('\\')
            .ok_or(STATUS_OBJECT_PATH_NOT_FOUND)?;
        let mut ino = ROOT;
        if !path.is_empty() {
            let mut components = path.split('\\').peekable();
            while let Some(component) = components.next() {
                let (spelling, child) =
                    self.vfs.lookup_windows(ino, component).map_err(|error| {
                        if error == FsError::NotFound && components.peek().is_some() {
                            STATUS_OBJECT_PATH_NOT_FOUND
                        } else {
                            fs_status(error)
                        }
                    })?;
                published(spelling);
                ino = child;
            }
        }
        Ok(ino)
    }

    fn copy_security(&self, output: Option<&mut [c_void]>) -> Result<u64> {
        if let Some(output) = output {
            if output.len() < self.security.len() {
                return Err(STATUS_BUFFER_TOO_SMALL.into());
            }
            // WinFsp supplies a writable, non-overlapping byte buffer of the checked size.
            unsafe {
                output
                    .as_mut_ptr()
                    .cast::<u8>()
                    .copy_from_nonoverlapping(self.security.as_ptr(), self.security.len())
            };
        }
        Ok(self.security.len() as u64)
    }

    fn open_data(&self, ino: u64, executable: bool) -> Result<u64> {
        let opened = if executable {
            self.runtime.block_on(self.vfs.open(ino)).map_err(fs_error)
        } else {
            // An overloaded dispatcher must still be able to handle metadata and close requests.
            let _slot = self
                .open_slots
                .try_acquire()
                .map_err(|_| STATUS_DEVICE_BUSY)?;
            let mut closing = self.closing.clone();
            self.runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = closing.wait_for(|closing| *closing) => {
                        Err(STATUS_CANCELLED.into())
                    }
                    opened = self.vfs.open(ino) => opened.map_err(fs_error),
                }
            })
        };
        Ok(opened?.fh)
    }

    fn file_info(&self, ino: u64, fh: Option<u64>) -> Result<FileInfo> {
        let mut info = file_info(self.vfs.attr(ino, fh).map_err(fs_error)?);
        match self.vfs.inode_kind(ino).map_err(fs_error)? {
            InodeKind::Tool | InodeKind::Search => {
                info.file_attributes |= FILE_ATTRIBUTE_REPARSE_POINT;
                info.reparse_tag = IO_REPARSE_TAG_SYMLINK;
            }
            InodeKind::Resource | InodeKind::SkillFile => {
                info.file_attributes |=
                    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
            }
            InodeKind::Directory => {}
        }
        Ok(info)
    }

    fn release(&self, open: OpenFile) {
        if let Some(fh) = open.fh {
            if let Some(control) = open.control {
                control.close();
                self.controls.remove(fh);
            }
            self.vfs.release(open.ino, fh);
        }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        // A dismount can discard still-open kernel handles without a Close callback.
        self.controls.drain(Duration::ZERO);
        self.vfs.clear_handles();
    }
}

impl FileSystemContext for Mount {
    type FileContext = OpenFile;

    fn get_security_by_name(
        &self,
        name: &U16CStr,
        output: Option<&mut [c_void]>,
        resolve_reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        if let Some(security) = resolve_reparse(name) {
            return Ok(security);
        }
        let ino = self.resolve(name, |_| {})?;
        Ok(FileSecurity {
            attributes: self.file_info(ino, None)?.file_attributes,
            reparse: false,
            sz_security_descriptor: self.copy_security(output)?,
        })
    }

    fn get_security(&self, _: &OpenFile, output: Option<&mut [c_void]>) -> Result<u64> {
        self.copy_security(output)
    }

    fn get_reparse_point_by_name(
        &self,
        name: &U16CStr,
        is_directory: bool,
        output: &mut [u8],
    ) -> Result<u64> {
        if is_directory {
            return Err(STATUS_NOT_A_REPARSE_POINT.into());
        }
        let ino = self.resolve(name, |_| {})?;
        if !matches!(
            self.vfs.inode_kind(ino).map_err(fs_error)?,
            InodeKind::Tool | InodeKind::Search
        ) {
            return Err(STATUS_NOT_A_REPARSE_POINT.into());
        }
        if !output.is_empty() {
            output
                .get_mut(..self.shim_link.len())
                .ok_or(STATUS_BUFFER_TOO_SMALL)?
                .copy_from_slice(&self.shim_link);
        }
        Ok(self.shim_link.len() as u64)
    }

    fn get_reparse_point(&self, _: &OpenFile, name: &U16CStr, output: &mut [u8]) -> Result<u64> {
        self.get_reparse_point_by_name(name, false, output)
    }

    fn open(
        &self,
        name: &U16CStr,
        options: u32,
        access: u32,
        out: &mut OpenFileInfo,
    ) -> Result<OpenFile> {
        if options & FILE_DELETE_ON_CLOSE != 0 || access & WRITE_ACCESS != 0 {
            return Err(STATUS_MEDIA_WRITE_PROTECTED.into());
        }
        let mut canonical = Vec::new();
        let ino = self.resolve(name, |component| {
            canonical.push(b'\\' as u16);
            canonical.extend(component.encode_utf16());
        })?;
        if canonical.is_empty() {
            canonical.push(b'\\' as u16);
        }
        let kind = self.vfs.inode_kind(ino).map_err(fs_error)?;
        let directory = kind == InodeKind::Directory;
        if directory && options & FILE_NON_DIRECTORY_FILE != 0 {
            return Err(STATUS_FILE_IS_A_DIRECTORY.into());
        }
        if !directory && options & FILE_DIRECTORY_FILE != 0 {
            return Err(STATUS_NOT_A_DIRECTORY.into());
        }

        let mut open = OpenFile {
            ino,
            fh: None,
            control: None,
        };
        if !directory && access & (FILE_READ_DATA | FILE_EXECUTE) != 0 {
            let executable = matches!(kind, InodeKind::Tool | InodeKind::Search);
            let fh = self.open_data(ino, executable)?;
            open.fh = Some(fh);
            if executable {
                let control = OpenControl::new(
                    self.vfs.clone(),
                    ino,
                    fh,
                    self.runtime.clone(),
                    self.budget.clone(),
                    self.wait_slots.clone(),
                    self.parse_slots.clone(),
                )
                .map_err(fs_error);
                let control = match control {
                    Ok(control) => Arc::new(control),
                    Err(error) => {
                        self.release(open);
                        return Err(error);
                    }
                };
                if let Err(error) = self.controls.insert(fh, &control) {
                    self.release(open);
                    return Err(error);
                }
                open.control = Some(control);
            }
        }

        match self.file_info(ino, open.fh) {
            Ok(info) => *out.as_mut() = info,
            Err(error) => {
                self.release(open);
                return Err(error);
            }
        }
        // The VFS limits a published relative path to 200 UTF-16 units.
        out.set_normalized_name(&canonical, None);
        Ok(open)
    }

    fn cleanup(&self, open: &OpenFile, _: Option<&U16CStr>, _: u32) {
        if let Some(control) = &open.control {
            control.close();
        }
    }

    fn close(&self, open: OpenFile) {
        self.release(open);
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        &self,
        _: &U16CStr,
        _: u32,
        _: u32,
        _: u32,
        _: Option<&[c_void]>,
        _: u64,
        _: Option<&[u8]>,
        _: bool,
        _: &mut OpenFileInfo,
    ) -> Result<OpenFile> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn overwrite(
        &self,
        _: &OpenFile,
        _: u32,
        _: bool,
        _: u64,
        _: Option<&[u8]>,
        _: &mut FileInfo,
    ) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn write(
        &self,
        _: &OpenFile,
        _: &[u8],
        _: u64,
        _: bool,
        _: bool,
        _: &mut FileInfo,
    ) -> Result<u32> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    #[allow(clippy::too_many_arguments)]
    fn set_basic_info(
        &self,
        _: &OpenFile,
        _: u32,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: &mut FileInfo,
    ) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn set_file_size(&self, _: &OpenFile, _: u64, _: bool, _: &mut FileInfo) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn set_delete(&self, _: &OpenFile, _: &U16CStr, _: bool) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn rename(&self, _: &OpenFile, _: &U16CStr, _: &U16CStr, _: bool) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn set_security(&self, _: &OpenFile, _: u32, _: ModificationDescriptor) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn set_volume_label(&self, _: &U16CStr, _: &mut VolumeInfo) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn set_extended_attributes(&self, _: &OpenFile, _: &[u8], _: &mut FileInfo) -> Result<()> {
        Err(STATUS_MEDIA_WRITE_PROTECTED.into())
    }

    fn read(&self, open: &OpenFile, output: &mut [u8], offset: u64) -> Result<u32> {
        if output.is_empty() {
            return Ok(0);
        }
        let fh = open.fh.ok_or(STATUS_INVALID_HANDLE)?;
        let bytes = self
            .vfs
            .read(open.ino, fh, offset, output.len() as u32)
            .map_err(fs_error)?;
        let bytes = bytes.as_ref();
        if bytes.is_empty() {
            return Err(STATUS_END_OF_FILE.into());
        }
        output[..bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len() as u32)
    }

    fn get_file_info(&self, open: &OpenFile, out: &mut FileInfo) -> Result<()> {
        *out = self.file_info(open.ino, open.fh)?;
        Ok(())
    }

    fn read_directory(
        &self,
        open: &OpenFile,
        _: Option<&U16CStr>,
        marker: DirMarker<'_>,
        output: &mut [u8],
    ) -> Result<u32> {
        let start = if let Some(marker) = marker.inner_as_cstr() {
            let name = marker.to_string().map_err(|_| STATUS_INVALID_PARAMETER)?;
            self.vfs
                .readdir(open.ino, 0)
                .map_err(fs_error)?
                .find(|entry| entry.name.eq_ignore_ascii_case(&name))
                .ok_or(STATUS_INVALID_PARAMETER)?
                .next_offset
        } else if open.ino == ROOT {
            // Windows does not publish dot entries at the volume root.
            2
        } else {
            0
        };
        let mut written = 0;
        for entry in self.vfs.readdir(open.ino, start).map_err(fs_error)? {
            let mut info = DirInfo::<255>::new();
            info.set_name(entry.name)?;
            *info.file_info_mut() = self.file_info(entry.ino, None)?;
            if !info.append_to_buffer(output, &mut written) {
                return Ok(written);
            }
        }
        DirInfo::<255>::finalize_buffer(output, &mut written);
        Ok(written)
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        out.total_size = 1024 * 1024 * 1024;
        out.free_size = 0;
        out.set_volume_label("mcpmount");
        Ok(())
    }

    fn control(&self, open: &OpenFile, code: u32, input: &[u8], output: &mut [u8]) -> Result<u32> {
        let control = open.control.as_ref().ok_or(STATUS_INVALID_DEVICE_REQUEST)?;
        let written = control
            .control(code, input, output)
            .map_err(control_status)?;
        Ok(written as u32)
    }

    fn dispatcher_stopped(&self, normally: bool) {
        if !normally {
            self.shutdown.request();
        }
    }
}

fn file_info(attr: Attr) -> FileInfo {
    let attributes = match attr.kind {
        FileKind::Directory => FILE_ATTRIBUTE_DIRECTORY,
        FileKind::File => FILE_ATTRIBUTE_READONLY,
    };
    let created = filetime(attr.timestamp);
    let modified = filetime(attr.modified);
    FileInfo {
        file_attributes: attributes,
        allocation_size: attr.size.saturating_add(ALLOCATION_UNIT - 1) & !(ALLOCATION_UNIT - 1),
        file_size: attr.size,
        index_number: attr.ino,
        creation_time: created,
        last_access_time: created,
        last_write_time: modified,
        change_time: modified,
        ..Default::default()
    }
}

fn filetime(time: SystemTime) -> u64 {
    const UNIX_EPOCH_FILETIME: i128 = 116_444_736_000_000_000;
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    };
    (UNIX_EPOCH_FILETIME + nanos.div_euclid(100)).clamp(0, i128::from(u64::MAX)) as u64
}

fn fs_error(error: FsError) -> FspError {
    fs_status(error).into()
}

fn fs_status(error: FsError) -> NTSTATUS {
    match error {
        FsError::NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        FsError::NotDirectory => STATUS_NOT_A_DIRECTORY,
        FsError::IsDirectory => STATUS_FILE_IS_A_DIRECTORY,
        FsError::BadHandle => STATUS_INVALID_HANDLE,
        FsError::NoAttribute => STATUS_NONEXISTENT_EA_ENTRY,
        FsError::NotTool => STATUS_INVALID_DEVICE_REQUEST,
        FsError::TooManyOpenFiles => STATUS_TOO_MANY_OPENED_FILES,
        FsError::SnapshotBudget => STATUS_DISK_FULL,
        FsError::Io => STATUS_IO_DEVICE_ERROR,
    }
}

fn control_status(error: ControlError) -> NTSTATUS {
    match error {
        ControlError::Unsupported => STATUS_INVALID_DEVICE_REQUEST,
        ControlError::Closed => STATUS_INVALID_HANDLE,
        ControlError::InvalidBuffer | ControlError::Protocol(ProtocolError::InvalidFrame) => {
            STATUS_INVALID_PARAMETER
        }
        ControlError::Protocol(ProtocolError::InputTooLarge) => STATUS_FILE_TOO_LARGE,
        ControlError::Protocol(ProtocolError::BudgetExceeded) => STATUS_DISK_FULL,
        ControlError::Protocol(ProtocolError::AlreadyRun | ProtocolError::NotReady) => {
            STATUS_INVALID_DEVICE_REQUEST
        }
    }
}
