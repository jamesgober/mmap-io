//! Windows backend for this crate: `CreateFileMappingW`,
//! `MapViewOfFile`, `FlushViewOfFile`, `UnmapViewOfFile`.
//!
//! The crate does not depend on `windows-sys`; the handful of
//! kernel32 entry points used here are declared by hand. `std` always links
//! kernel32 on Windows, so no `#[link]` attribute is needed.
//!
//! References (MSDN):
//! - CreateFileMappingW: <https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-createfilemappingw>
//! - MapViewOfFile: <https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-mapviewoffile>
//! - FlushViewOfFile: <https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-flushviewoffile>
//! - UnmapViewOfFile: <https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-unmapviewoffile>
//! - GetSystemInfo: <https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-getsysteminfo>

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::windows::io::AsRawHandle;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

use super::range::Layout;
use super::{Access, Exclude, FlushLevel, MapFlags, Protection};

type Handle = *mut c_void;
type Bool = i32;
type Dword = u32;

// Page protection and view access constants (winnt.h / memoryapi.h).
const PAGE_READONLY: Dword = 0x02;
const PAGE_READWRITE: Dword = 0x04;
const PAGE_WRITECOPY: Dword = 0x08;
const FILE_MAP_COPY: Dword = 0x0001;
const FILE_MAP_WRITE: Dword = 0x0002;
const FILE_MAP_READ: Dword = 0x0004;

/// `INVALID_HANDLE_VALUE`: passed to `CreateFileMappingW` to request a
/// section backed by the system paging file (an anonymous mapping).
const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

/// Layout of `SYSTEM_INFO` (sysinfoapi.h). Field names are snake_case
/// because `#[repr(C)]` layout depends only on order and types.
#[repr(C)]
struct SystemInfo {
    processor_architecture: u16,
    reserved: u16,
    page_size: Dword,
    minimum_application_address: *mut c_void,
    maximum_application_address: *mut c_void,
    active_processor_mask: usize,
    number_of_processors: Dword,
    processor_type: Dword,
    allocation_granularity: Dword,
    processor_level: u16,
    processor_revision: u16,
}

extern "system" {
    fn CreateFileMappingW(
        file: Handle,
        attributes: *mut c_void,
        protect: Dword,
        maximum_size_high: Dword,
        maximum_size_low: Dword,
        name: *const u16,
    ) -> Handle;
    fn MapViewOfFile(
        mapping: Handle,
        desired_access: Dword,
        offset_high: Dword,
        offset_low: Dword,
        bytes_to_map: usize,
    ) -> *mut c_void;
    fn FlushViewOfFile(base: *const c_void, bytes_to_flush: usize) -> Bool;
    fn UnmapViewOfFile(base: *const c_void) -> Bool;
    fn CloseHandle(object: Handle) -> Bool;
    fn GetSystemInfo(info: *mut SystemInfo);
    fn VirtualProtect(
        address: *mut c_void,
        size: usize,
        new_protect: Dword,
        old_protect: *mut Dword,
    ) -> Bool;
}

/// How a view is backed, which decides what `flush` must do.
#[derive(Debug)]
pub(crate) enum Backing {
    /// Read-only, copy-on-write, or paging-file (anonymous) view:
    /// nothing to write back, so flush is a validated no-op.
    Private,
    /// Shared writable file view. Holds a duplicate of the caller's
    /// file handle (`File::try_clone`, i.e. `DuplicateHandle` with
    /// `DUPLICATE_SAME_ACCESS`) so a durable flush can call
    /// `FlushFileBuffers` after the caller's `File` is gone. The
    /// duplicate is closed when the mapping drops. (Approach follows
    /// memmap2, MIT/Apache-2.0.)
    Shared(File),
}

impl Backing {
    /// A read-only view comes from a `PAGE_READONLY` section, whose
    /// views can never be given write access (`VirtualProtect` fails),
    /// and it holds no file handle for a durable flush. Always fails.
    pub(crate) fn mark_shared_writable(&mut self) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a read-only file mapping cannot be made writable on Windows: its section \
             was created with PAGE_READONLY; map the file with map_mut and use \
             make_read_only / make_mut to switch",
        ))
    }
}

#[derive(Clone, Copy)]
struct Granularity {
    page: usize,
    allocation: usize,
}

static GRANULARITY: OnceLock<Granularity> = OnceLock::new();

fn granularity() -> Granularity {
    *GRANULARITY.get_or_init(|| {
        let mut info = MaybeUninit::<SystemInfo>::uninit();
        // SAFETY: `GetSystemInfo` writes a complete SYSTEM_INFO into
        // caller-provided storage and has no failure mode (MSDN). The
        // pointer is to a correctly sized and aligned `MaybeUninit`
        // slot, so `assume_init` afterwards is sound.
        let info = unsafe {
            GetSystemInfo(info.as_mut_ptr());
            info.assume_init()
        };
        // u32 -> usize is lossless on every Windows target (32 or
        // 64-bit pointers). A zero or non-power-of-two value is
        // rejected by the callers below rather than divided by.
        Granularity {
            page: info.page_size as usize,
            allocation: info.allocation_granularity as usize,
        }
    })
}

/// System page size, validated to be a non-zero power of two.
pub(crate) fn page_size() -> io::Result<usize> {
    let page = granularity().page;
    if page.is_power_of_two() {
        Ok(page)
    } else {
        Err(io::Error::other(format!(
            "GetSystemInfo reported an invalid page size ({page})"
        )))
    }
}

/// Offset granularity for `MapViewOfFile`: the system allocation
/// granularity (typically 64 KiB), not the page size. MSDN: the
/// combination of the high and low offsets "must be a multiple of the
/// memory allocation granularity of the system".
pub(crate) fn offset_granularity() -> io::Result<usize> {
    let gran = granularity().allocation;
    if gran.is_power_of_two() {
        Ok(gran)
    } else {
        Err(io::Error::other(format!(
            "GetSystemInfo reported an invalid allocation granularity ({gran})"
        )))
    }
}

/// Split a 64-bit value into the (high, low) DWORD pair Win32 expects.
#[inline]
fn split_u64(value: u64) -> (Dword, Dword) {
    // Shifting right by 32 leaves at most 32 significant bits and the
    // mask keeps exactly 32, so both casts are lossless.
    ((value >> 32) as Dword, (value & 0xFFFF_FFFF) as Dword)
}

/// Create a section for `source` and map one view of it.
///
/// # Safety
///
/// `source` must be a valid file handle (or `INVALID_HANDLE_VALUE`
/// with a non-zero `max_size` for a paging-file section). `map_len`
/// must be non-zero and the view `[offset, offset + map_len)` must lie
/// inside the section. `offset` must be a multiple of the allocation
/// granularity.
unsafe fn map_view(
    source: Handle,
    protect: Dword,
    access: Dword,
    max_size: u64,
    offset: u64,
    map_len: usize,
) -> io::Result<NonNull<u8>> {
    let (max_high, max_low) = split_u64(max_size);
    // SAFETY: `source` is valid per the caller's contract. A null
    // security-attributes pointer and a null name are documented as
    // "default security" and "unnamed object". A maximum size of 0
    // means "the current size of the file" (the file must be non-empty,
    // which the caller guarantees by never mapping a zero-length
    // window). Failure returns NULL and sets the thread's last error.
    let section = unsafe {
        CreateFileMappingW(
            source,
            ptr::null_mut(),
            protect,
            max_high,
            max_low,
            ptr::null(),
        )
    };
    if section.is_null() {
        return Err(io::Error::last_os_error());
    }
    let (off_high, off_low) = split_u64(offset);
    // SAFETY: `section` is the live section handle created above.
    // `offset` is a multiple of the allocation granularity and the view
    // lies inside the section (caller contract), which are MSDN's
    // preconditions; violations would only make the call fail, not
    // corrupt memory. A successful call returns the base of a fresh
    // view that no other code references.
    let view = unsafe { MapViewOfFile(section, access, off_high, off_low, map_len) };
    // Capture the error before CloseHandle can overwrite the thread's
    // last-error value.
    let map_err = if view.is_null() {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    // SAFETY: `section` is a handle this function owns and closes
    // exactly once. MSDN (CreateFileMappingW): mapped views hold their
    // own reference to the section, so closing the handle here does not
    // invalidate `view`; the section is destroyed when the last view is
    // unmapped. Closing early means no section handle is held for the
    // mapping's lifetime. A close failure is not actionable here.
    unsafe { CloseHandle(section) };
    if let Some(err) = map_err {
        return Err(err);
    }
    match NonNull::new(view.cast::<u8>()) {
        Some(base) => Ok(base),
        // Unreachable: null was handled above. Kept as an error path
        // so there is no panic and no unchecked conversion.
        None => Err(io::Error::other("MapViewOfFile returned a null view")),
    }
}

/// Map `layout` of `file` with the requested access.
///
/// `extra` is accepted for parity with the Unix backend; Windows has
/// no equivalent of `MAP_POPULATE` or `MAP_HUGETLB` for file views.
///
/// # Safety
///
/// `layout.map_len` must be non-zero and `layout` must have come from
/// [`super::range::layout`] for a window inside the file. The caller
/// owns the view and must release it with [`unmap`] exactly once.
pub(crate) unsafe fn map_file(
    file: &File,
    access: Access,
    layout: &Layout,
    extra: MapFlags,
) -> io::Result<(NonNull<u8>, Backing)> {
    let _ = extra;
    let (protect, view_access, backing) = match access {
        Access::Read => (PAGE_READONLY, FILE_MAP_READ, Backing::Private),
        Access::Write => (
            PAGE_READWRITE,
            FILE_MAP_READ | FILE_MAP_WRITE,
            // Duplicate before mapping so a failure here leaves
            // nothing to undo.
            Backing::Shared(file.try_clone()?),
        ),
        Access::Copy => (PAGE_WRITECOPY, FILE_MAP_COPY, Backing::Private),
    };
    // SAFETY: the handle is borrowed from a live `File`. The window
    // `[aligned_offset, aligned_offset + map_len)` lies inside the file
    // (resolve_len + layout), map_len is non-zero, and aligned_offset is
    // a multiple of `offset_granularity()`; together these satisfy
    // `map_view`'s contract. A maximum size of 0 maps the current file
    // size without growing the file.
    let base = unsafe {
        map_view(
            file.as_raw_handle(),
            protect,
            view_access,
            0,
            layout.aligned_offset,
            layout.map_len,
        )?
    };
    Ok((base, backing))
}

/// Create a private, zero-filled read-write mapping of `map_len`
/// bytes backed by the system paging file. Returns the view, its
/// backing, and the view length (always `map_len`: large pages need
/// `SeLockMemoryPrivilege` and are not used, so `extra.huge` and
/// `extra.populate` are ignored).
///
/// # Safety
///
/// `map_len` must be non-zero. The caller owns the view and must
/// release it with [`unmap`] exactly once.
pub(crate) unsafe fn map_anon(
    map_len: usize,
    extra: MapFlags,
) -> io::Result<(NonNull<u8>, Backing, usize)> {
    let _ = extra;
    let size = u64::try_from(map_len).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("anonymous mapping length {map_len} does not fit in u64"),
        )
    })?;
    // SAFETY: INVALID_HANDLE_VALUE with an explicit non-zero maximum
    // size asks for a paging-file-backed section of exactly `size`
    // bytes (MSDN). Such sections are zero-initialised. The view covers
    // the whole section from offset 0, which is trivially aligned.
    let base = unsafe {
        map_view(
            INVALID_HANDLE_VALUE,
            PAGE_READWRITE,
            FILE_MAP_READ | FILE_MAP_WRITE,
            size,
            0,
            map_len,
        )?
    };
    Ok((base, Backing::Private, map_len))
}

/// Write back `count` bytes starting at `addr`.
///
/// `Start` and `Written` call `FlushViewOfFile` only. MSDN: that call
/// writes the dirty pages to the file system but "does not flush the
/// file metadata, and it does not wait to return until the changes are
/// flushed from the underlying hardware disk cache". `Durable`
/// therefore follows it with `FlushFileBuffers` on the duplicated file
/// handle (via `File::sync_data`), which is what makes the flush
/// durable.
///
/// # Safety
///
/// `count` must be non-zero and `[addr, addr + count)` must lie inside
/// a live view created by this module. Both hold when `addr`/`count`
/// come from [`super::range::flush_span`] applied to that view.
pub(crate) unsafe fn flush(
    addr: *mut u8,
    count: usize,
    backing: &Backing,
    mode: FlushLevel,
) -> io::Result<()> {
    match backing {
        Backing::Private => Ok(()),
        // SAFETY: the caller's contract.
        Backing::Shared(file) => unsafe { flush_shared(addr, count, file, mode) },
    }
}

/// [`flush`] for a shared writable view of `file`.
///
/// # Safety
///
/// As for [`flush`].
pub(crate) unsafe fn flush_shared(
    addr: *mut u8,
    count: usize,
    file: &File,
    mode: FlushLevel,
) -> io::Result<()> {
    // SAFETY: the range lies inside a live view (caller contract) and
    // `count` is non-zero; MSDN documents that a count of zero means "to the
    // end of the mapping", which `flush_span` never produces.
    // FlushViewOfFile only writes pages back; it does not touch their
    // contents.
    let ok = unsafe { FlushViewOfFile(addr.cast::<c_void>().cast_const(), count) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    match mode {
        FlushLevel::Start | FlushLevel::Written => Ok(()),
        // `File::sync_data` is `FlushFileBuffers` on Windows.
        FlushLevel::Durable => file.sync_data(),
    }
}

/// `FlushFileBuffers`, which is what `File::sync_data` calls here.
pub(crate) fn sync(file: &File) -> io::Result<()> {
    file.sync_data()
}

/// Length of `file` in bytes. One system call, where `File::metadata` makes
/// two or more.
pub(crate) fn file_len(file: &File) -> io::Result<u64> {
    extern "system" {
        fn GetFileSizeEx(file: Handle, size: *mut i64) -> Bool;
    }
    let mut size = 0;
    // SAFETY: a handle borrowed from a live `File` and a valid place for
    // the result.
    if unsafe { GetFileSizeEx(file.as_raw_handle(), &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    u64::try_from(size).map_err(|_| io::Error::other("the system reported a negative file size"))
}

/// Growing in place. The documented functions cannot do it: a section made
/// by `CreateFileMappingW` cannot be extended through any of them.
mod nt {
    use super::{c_void, io, Dword, Handle};

    #[link(name = "ntdll")]
    extern "system" {
        pub(super) fn NtCreateSection(
            section: *mut Handle,
            access: Dword,
            attributes: *const c_void,
            maximum_size: *const i64,
            page_protection: Dword,
            attributes_of_allocation: Dword,
            file: Handle,
        ) -> i32;
        pub(super) fn NtMapViewOfSection(
            section: Handle,
            process: Handle,
            base: *mut *mut c_void,
            zero_bits: usize,
            commit_size: usize,
            offset: *mut i64,
            view_size: *mut usize,
            inherit: Dword,
            allocation_type: Dword,
            protection: Dword,
        ) -> i32;
        pub(super) fn NtExtendSection(section: Handle, new_size: *mut i64) -> i32;
        fn RtlNtStatusToDosError(status: i32) -> Dword;
    }

    pub(super) const SECTION_MAP_WRITE: Dword = 0x02;
    pub(super) const SECTION_MAP_READ: Dword = 0x04;
    pub(super) const SECTION_EXTEND_SIZE: Dword = 0x10;
    pub(super) const SEC_COMMIT: Dword = 0x0800_0000;
    pub(super) const MEM_RESERVE: Dword = 0x2000;
    pub(super) const VIEW_UNMAP: Dword = 2;
    pub(super) const CURRENT_PROCESS: Handle = -1_isize as Handle;

    /// Negative values are errors.
    pub(super) fn check(status: i32) -> io::Result<()> {
        if status >= 0 {
            return Ok(());
        }
        // SAFETY: takes and returns a number.
        let code = unsafe { RtlNtStatusToDosError(status) };
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// A section handle, closed when dropped.
pub(crate) struct Section(Handle);

impl Drop for Section {
    fn drop(&mut self) {
        // SAFETY: this value owns the handle.
        unsafe { CloseHandle(self.0) };
    }
}

/// A section as long as the file is now.
fn whole_file(file: &File, protection: Dword) -> io::Result<Section> {
    // SAFETY: a handle borrowed from a live `File`, default attributes, no
    // name, and a size of 0 for "as long as the file", which does not change
    // the file.
    let section = unsafe {
        CreateFileMappingW(
            file.as_raw_handle(),
            ptr::null_mut(),
            protection,
            0,
            0,
            ptr::null(),
        )
    };
    if section.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Section(section))
    }
}

/// Address space that views can be put into (Windows 10 1803 and later).
/// Looked up at run time: a program linked against these functions would not
/// start on an older system.
mod placeholder {
    use super::{c_void, Dword, Handle};
    use std::sync::OnceLock;

    type VirtualAlloc2 = unsafe extern "system" fn(
        process: Handle,
        base: *mut c_void,
        size: usize,
        allocation_type: Dword,
        protection: Dword,
        parameters: *mut c_void,
        parameter_count: Dword,
    ) -> *mut c_void;
    type MapViewOfFile3 = unsafe extern "system" fn(
        section: Handle,
        process: Handle,
        base: *mut c_void,
        offset: u64,
        view_size: usize,
        allocation_type: Dword,
        protection: Dword,
        parameters: *mut c_void,
        parameter_count: Dword,
    ) -> *mut c_void;

    #[derive(Clone, Copy)]
    pub(super) struct Calls {
        pub(super) reserve: VirtualAlloc2,
        pub(super) map: MapViewOfFile3,
    }

    extern "system" {
        fn GetModuleHandleA(name: *const u8) -> Handle;
        fn GetProcAddress(module: Handle, name: *const u8) -> *const c_void;
        pub(super) fn VirtualFree(address: *mut c_void, size: usize, free_type: Dword) -> i32;
    }

    pub(super) const MEM_RESERVE_PLACEHOLDER: Dword = 0x0004_0000;
    pub(super) const MEM_REPLACE_PLACEHOLDER: Dword = 0x4000;
    pub(super) const MEM_COALESCE_PLACEHOLDERS: Dword = 1;
    pub(super) const MEM_PRESERVE_PLACEHOLDER: Dword = 2;
    pub(super) const MEM_RELEASE: Dword = 0x8000;
    pub(super) const PAGE_NOACCESS: Dword = 1;

    pub(super) fn calls() -> Option<Calls> {
        static CALLS: OnceLock<Option<Calls>> = OnceLock::new();
        *CALLS.get_or_init(|| {
            // SAFETY: names that end in a zero; the results are checked. The
            // module is part of every process and is never unloaded.
            let (reserve, map) = unsafe {
                let module = GetModuleHandleA(b"kernelbase.dll\0".as_ptr());
                if module.is_null() {
                    return None;
                }
                (
                    GetProcAddress(module, b"VirtualAlloc2\0".as_ptr()),
                    GetProcAddress(module, b"MapViewOfFile3\0".as_ptr()),
                )
            };
            if reserve.is_null() || map.is_null() {
                return None;
            }
            // SAFETY: not null, and the addresses of exactly these functions,
            // whose signatures are documented in memoryapi.h.
            unsafe {
                Some(Calls {
                    reserve: std::mem::transmute::<*const c_void, VirtualAlloc2>(reserve),
                    map: std::mem::transmute::<*const c_void, MapViewOfFile3>(map),
                })
            }
        })
    }
}

/// Views of one file, one behind the other, in address space that was set
/// aside for the whole capacity. Each is made when the file has grown past
/// the last page of the one before.
///
/// This is how a file is followed whose handle has no right to write. The
/// system then refuses to extend a view, but the file may still grow.
pub(crate) struct Stretches {
    base: *mut u8,
    /// A multiple of `page`.
    capacity: usize,
    page: usize,
    /// Where each view ends, in bytes from `base`: multiples of `page`. The
    /// rest up to `capacity` is one placeholder.
    ends: Vec<usize>,
    calls: placeholder::Calls,
}

impl Stretches {
    /// # Safety
    ///
    /// `capacity` is a non-zero multiple of the page size.
    unsafe fn reserve(calls: placeholder::Calls, capacity: usize) -> io::Result<Self> {
        let page = page_size()?;
        // SAFETY: this process, no fixed address, a non-zero multiple of the
        // page size (caller contract). Nothing can be accessed yet.
        let base = unsafe {
            (calls.reserve)(
                nt::CURRENT_PROCESS,
                ptr::null_mut(),
                capacity,
                nt::MEM_RESERVE | placeholder::MEM_RESERVE_PLACEHOLDER,
                placeholder::PAGE_NOACCESS,
                ptr::null_mut(),
                0,
            )
        };
        if base.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            base: base.cast::<u8>(),
            capacity,
            page,
            ends: Vec::new(),
            calls,
        })
    }

    fn mapped(&self) -> usize {
        self.ends.last().copied().unwrap_or(0)
    }

    /// Make the first `file_len` bytes accessible.
    ///
    /// # Safety
    ///
    /// `file_len <= capacity`, and `file` is the file of the views made so
    /// far.
    unsafe fn extend(&mut self, file: &File, file_len: usize) -> io::Result<()> {
        let start = self.mapped();
        if file_len <= start {
            // The last page was mapped whole. The system shows what is
            // written behind the old end of the file.
            return Ok(());
        }
        // At most `capacity`, a multiple of the page size.
        let end = file_len.next_multiple_of(self.page);
        let section = whole_file(file, PAGE_READONLY)?;
        self.ends.reserve(1);
        // In bounds: `start < capacity`.
        let at = self.base.wrapping_add(start).cast::<c_void>();
        if end < self.capacity {
            // SAFETY: `[start, capacity)` is one placeholder; this cuts it in
            // two at `end`, a page boundary inside it.
            let cut = unsafe {
                placeholder::VirtualFree(
                    at,
                    end - start,
                    placeholder::MEM_RELEASE | placeholder::MEM_PRESERVE_PLACEHOLDER,
                )
            };
            if cut == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: a live section, this process, and a placeholder of exactly
        // the pages of this view, so no memory in use is replaced. The size
        // is the exact number of bytes, because the view may not be longer
        // than the file; the system rounds it up to the placeholder.
        let view = unsafe {
            (self.calls.map)(
                section.0,
                nt::CURRENT_PROCESS,
                at,
                start as u64,
                file_len - start,
                placeholder::MEM_REPLACE_PLACEHOLDER,
                PAGE_READONLY,
                ptr::null_mut(),
                0,
            )
        };
        if view.is_null() {
            let error = io::Error::last_os_error();
            if end < self.capacity {
                // SAFETY: the two placeholders from above, side by side. If
                // joining them fails, later calls fail as well, and some
                // address space stays reserved.
                unsafe {
                    placeholder::VirtualFree(
                        at,
                        self.capacity - start,
                        placeholder::MEM_RELEASE | placeholder::MEM_COALESCE_PLACEHOLDERS,
                    )
                };
            }
            return Err(error);
        }
        self.ends.push(end);
        Ok(())
    }
}

impl Drop for Stretches {
    fn drop(&mut self) {
        let mut start = 0;
        for end in &self.ends {
            let view = self.base.wrapping_add(start).cast::<c_void>();
            // SAFETY: the start of a view this value made. No reference into
            // it is left: see `GrowView::unmap`.
            unsafe { UnmapViewOfFile(view.cast_const()) };
            start = *end;
        }
        if start < self.capacity {
            let rest = self.base.wrapping_add(start).cast::<c_void>();
            // SAFETY: the start of the placeholder behind the views. A size
            // of 0 stands for all of it.
            unsafe { placeholder::VirtualFree(rest, 0, placeholder::MEM_RELEASE) };
        }
    }
}

/// What is behind a [`GrowMmap`](crate::GrowMmap): address space for the
/// whole capacity, of which the part that the file has is accessible.
pub(crate) enum GrowView {
    /// One view that the system extends. Needs the right to write anywhere
    /// in the file.
    Section(Section),
    /// One view per stretch, for all other readable files.
    Stretches(Stretches),
}

/// Whether [`map_growable`] will accept the empty `file` once it has
/// content.
pub(crate) fn check_growable(file: &File, writable: bool) -> io::Result<()> {
    const ERROR_FILE_INVALID: i32 = 1006;
    let check = |protection| match whole_file(file, protection) {
        // The rights are checked first. This one means the file is empty.
        Err(error) if error.raw_os_error() != Some(ERROR_FILE_INVALID) => Err(error),
        // Or another thread filled the file meanwhile.
        _ => Ok(()),
    };
    match check(PAGE_READWRITE) {
        Err(error) if stretches_instead(&error, writable).is_some() => check(PAGE_READONLY),
        done => done,
    }
}

/// How to go on after the system refused an extendable view.
fn stretches_instead(error: &io::Error, writable: bool) -> Option<placeholder::Calls> {
    let denied = error.kind() == io::ErrorKind::PermissionDenied;
    placeholder::calls().filter(|_| denied && !writable)
}

/// Map `file`, which has `file_len` bytes, with address space for
/// `capacity` bytes.
///
/// # Safety
///
/// `0 < file_len <= capacity`, and `capacity` is a multiple of the page size
/// and at most `isize::MAX`. `file_len` is not larger than the file, or the
/// file is made that long. Only the first `file_len` bytes may be touched,
/// until [`GrowView::extend`]. The view is released with
/// [`GrowView::unmap`].
pub(crate) unsafe fn map_growable(
    file: &File,
    writable: bool,
    file_len: usize,
    capacity: usize,
) -> io::Result<(NonNull<u8>, GrowView)> {
    // SAFETY: the caller's contract is the same.
    match unsafe { map_extendable(file, writable, file_len, capacity) } {
        Err(error) => {
            let Some(calls) = stretches_instead(&error, writable) else {
                return Err(error);
            };
            // SAFETY: a non-zero multiple of the page size, and
            // `file_len <= capacity` (caller contract).
            let views = unsafe {
                let mut views = Stretches::reserve(calls, capacity)?;
                views.extend(file, file_len)?;
                views
            };
            match NonNull::new(views.base) {
                Some(base) => Ok((base, GrowView::Stretches(views))),
                None => Err(io::Error::other("the system returned a null view")),
            }
        }
        done => done,
    }
}

/// # Safety
///
/// As for [`map_growable`].
unsafe fn map_extendable(
    file: &File,
    writable: bool,
    file_len: usize,
    capacity: usize,
) -> io::Result<(NonNull<u8>, GrowView)> {
    let size = section_size(file_len)?;
    let mut handle: Handle = ptr::null_mut();
    // SAFETY: valid places for the handle and the size, default attributes,
    // a handle borrowed from a live `File`. The section is writable also for
    // a read-only view: the system extends no other kind.
    nt::check(unsafe {
        nt::NtCreateSection(
            &mut handle,
            nt::SECTION_MAP_READ | nt::SECTION_MAP_WRITE | nt::SECTION_EXTEND_SIZE,
            ptr::null(),
            &size,
            PAGE_READWRITE,
            nt::SEC_COMMIT,
            file.as_raw_handle(),
        )
    })?;
    let section = Section(handle);
    let mut base: *mut c_void = ptr::null_mut();
    let mut view_size = capacity;
    let protection = if writable {
        PAGE_READWRITE
    } else {
        PAGE_READONLY
    };
    // SAFETY: the live section from above, this process, and valid places
    // for the results. With a null base the system picks a free range, so no
    // existing memory is touched. MEM_RESERVE lets the view be larger than
    // the section; the rest is address space without access.
    nt::check(unsafe {
        nt::NtMapViewOfSection(
            section.0,
            nt::CURRENT_PROCESS,
            &mut base,
            0,
            0,
            ptr::null_mut(),
            &mut view_size,
            nt::VIEW_UNMAP,
            nt::MEM_RESERVE,
            protection,
        )
    })?;
    match NonNull::new(base.cast::<u8>()) {
        Some(base) => Ok((base, GrowView::Section(section))),
        None => Err(io::Error::other("the system returned a null view")),
    }
}

fn section_size(len: usize) -> io::Result<i64> {
    i64::try_from(len).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

impl GrowView {
    /// Make the first `file_len` bytes accessible.
    ///
    /// # Safety
    ///
    /// `file` is the file of this view and has that many bytes, which are at
    /// most its capacity.
    pub(crate) unsafe fn extend(&mut self, file: &File, file_len: usize) -> io::Result<()> {
        match self {
            Self::Section(section) => {
                let mut size = section_size(file_len)?;
                // SAFETY: the live section this value owns and a valid place
                // for the size. Extending makes more of the view accessible
                // and changes nothing about the part that already is. The
                // file already has this length, so it is not changed either.
                nt::check(unsafe { nt::NtExtendSection(section.0, &mut size) })
            }
            // SAFETY: the caller's contract.
            Self::Stretches(views) => unsafe { views.extend(file, file_len) },
        }
    }

    /// # Safety
    ///
    /// `base` belongs to this view, and no reference into it outlives this
    /// call.
    pub(crate) unsafe fn unmap(self, base: NonNull<u8>, _capacity: usize) {
        match self {
            Self::Section(_section) => {
                // SAFETY: the caller's contract. The section closes
                // afterwards.
                unsafe { UnmapViewOfFile(base.as_ptr().cast::<c_void>().cast_const()) };
            }
            Self::Stretches(views) => drop(views),
        }
    }
}

/// Change the protection of a whole view.
///
/// # Safety
///
/// `base` / `os_len` must describe exactly one live view created by
/// [`map_file`] or [`map_anon`]. The caller must own the view by value
/// with no Rust reference into it alive, because removing write access
/// while a `&mut [u8]` exists, or adding it while other code relies on
/// the bytes being read-only, would break those references.
pub(crate) unsafe fn protect(base: *mut u8, os_len: usize, prot: Protection) -> io::Result<()> {
    let new_protect = match prot {
        Protection::ReadOnly => PAGE_READONLY,
        Protection::ReadWrite => PAGE_READWRITE,
        Protection::WriteCopy => PAGE_WRITECOPY,
    };
    let mut old: Dword = 0;
    // SAFETY: MSDN (VirtualProtect): every page of
    // `[base, base + os_len)` must lie in one region reserved by
    // `MapViewOfFile`, which holds because `base` is the start of one
    // live view of `os_len` bytes (caller contract). `old` is a valid,
    // writable `DWORD` that the call fills in (it must not be null).
    // A protection the view's section does not allow (for example
    // write access on a view of a PAGE_READONLY section) makes the call
    // fail instead of changing anything. No Rust reference into the
    // view is alive (caller contract).
    let ok = unsafe { VirtualProtect(base.cast::<c_void>(), os_len, new_protect, &mut old) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Apply `advice` to `count` bytes starting at `addr`. Only `WillNeed`
/// does something on Windows (`PrefetchVirtualMemory`); the others are
/// accepted and ignored.
///
/// # Safety
///
/// `[addr, addr + count)` must lie inside a live view created by this
/// module, with `count > 0`.
pub(crate) unsafe fn advise(addr: *mut u8, count: usize, advice: crate::Advice) -> io::Result<()> {
    #[repr(C)]
    struct MemoryRangeEntry {
        virtual_address: *mut c_void,
        number_of_bytes: usize,
    }
    extern "system" {
        fn PrefetchVirtualMemory(
            process: Handle,
            number_of_entries: usize,
            virtual_addresses: *const MemoryRangeEntry,
            flags: Dword,
        ) -> Bool;
        fn GetCurrentProcess() -> Handle;
    }
    if advice != crate::Advice::WillNeed {
        return Ok(());
    }
    let entry = MemoryRangeEntry {
        virtual_address: addr.cast::<c_void>(),
        number_of_bytes: count,
    };
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle with full
    // rights. One entry is passed and `entry` lives for the call; it
    // describes a range inside a live view (caller contract). The
    // reserved flags argument is 0. The call only asks the memory
    // manager to read the pages in; it does not retain the pointer or
    // modify the bytes.
    // Reference: https://learn.microsoft.com/en-us/windows/win32/api/memoryapi/nf-memoryapi-prefetchvirtualmemory
    let ok = unsafe { PrefetchVirtualMemory(GetCurrentProcess(), 1, &entry, 0) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Windows has no `fork`, and no way to keep a part of the memory out of
/// every kind of crash dump.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn exclude(_base: *mut u8, _os_len: usize, from: Exclude) -> io::Result<()> {
    match from {
        Exclude::Fork => Ok(()),
        Exclude::Dumps => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows cannot keep memory out of crash dumps",
        )),
    }
}

/// Windows has no such hint.
///
/// # Safety
///
/// Trivially safe; `unsafe` only to match the other backends.
pub(crate) unsafe fn prefer_huge_pages(_base: *mut u8, _os_len: usize) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Windows has no hint for huge pages",
    ))
}

/// Lock (`lock == true`) or unlock `count` bytes at `addr` in the
/// working set (`VirtualLock` / `VirtualUnlock`). Unlocking pages that
/// are not locked succeeds, as `munlock` does: `VirtualUnlock` refuses
/// the whole range (`ERROR_NOT_LOCKED`) if one page of it is not locked,
/// so the range is then unlocked page by page.
///
/// # Safety
///
/// `[addr, addr + count)` must lie inside a live view created by this
/// module, with `count > 0`.
pub(crate) unsafe fn lock(addr: *mut u8, count: usize, lock: bool) -> io::Result<()> {
    extern "system" {
        fn VirtualLock(address: *const c_void, size: usize) -> Bool;
        fn VirtualUnlock(address: *const c_void, size: usize) -> Bool;
    }
    const ERROR_NOT_LOCKED: i32 = 158;
    let call = |addr: *mut u8, count: usize| {
        let addr = addr.cast::<c_void>().cast_const();
        // SAFETY: the range is non-empty and inside one live view (caller
        // contract; the single pages below are parts of it), as
        // VirtualLock / VirtualUnlock require. Neither call reads or
        // writes the bytes; they only change working-set pinning.
        let ok = unsafe {
            if lock {
                VirtualLock(addr, count)
            } else {
                VirtualUnlock(addr, count)
            }
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    let not_locked = |e: &io::Error| !lock && e.raw_os_error() == Some(ERROR_NOT_LOCKED);
    match call(addr, count) {
        Err(e) if not_locked(&e) => {}
        done => return done,
    }
    let page = page_size()?;
    // `count > 0`; the last page may be covered only in part.
    for start in (0..count).step_by(page) {
        match call(addr.wrapping_add(start), page.min(count - start)) {
            Err(e) if !not_locked(&e) => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// Release a view. Errors are ignored: this runs from `Drop`, and
/// `UnmapViewOfFile` only fails for addresses this module never
/// produces. Dropping `backing` afterwards closes the duplicated file
/// handle, if any.
///
/// # Safety
///
/// `base` must be the start of exactly one live view created by
/// [`map_file`] or [`map_anon`], and no reference into it may outlive
/// this call.
pub(crate) unsafe fn unmap(base: *mut u8, _map_len: usize, _backing: &Backing) {
    // SAFETY: forwarded from the caller's contract. `base` is the
    // address MapViewOfFile returned, which is what UnmapViewOfFile
    // requires; the whole view is released.
    unsafe { UnmapViewOfFile(base.cast::<c_void>().cast_const()) };
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use std::io::Write;

    /// A view that cannot be made leaves the ones before it alone, and the
    /// next attempt works.
    #[test]
    fn a_failed_stretch_can_be_repeated() {
        let mut file = tempfile::tempfile().expect("file");
        let page = page_size().expect("page");
        let calls = placeholder::calls().expect("Windows 10 1803 or later");
        file.write_all(&[1; 10]).expect("write");
        for capacity in [3 * page, 8 * page] {
            // SAFETY: a multiple of the page size. The lengths are at most
            // the capacity, and only bytes that the file has are read.
            unsafe {
                let mut views = Stretches::reserve(calls, capacity).expect("reserve");
                // Longer than the file, which the system refuses. Before
                // the first view and after one.
                views.extend(&file, 3 * page).expect_err("too long");
                assert_eq!(views.mapped(), 0);
                views.extend(&file, 10).expect("first");
                views.extend(&file, 3 * page).expect_err("too long");
                assert_eq!(views.mapped(), page);
                assert_eq!(views.base.add(9).read(), 1);

                let mut longer = file.try_clone().expect("clone");
                longer.write_all(&vec![2; 3 * page - 10]).expect("write");
                views.extend(&file, 3 * page).expect("second");
                assert_eq!(views.base.add(9).read(), 1);
                assert_eq!(views.base.add(10).read(), 2);
                assert_eq!(views.base.add(3 * page - 1).read(), 2);
            }
            file.set_len(10).expect("shorten, nothing is mapped");
            std::io::Seek::seek(&mut file, std::io::SeekFrom::End(0)).expect("seek");
        }
    }
}
