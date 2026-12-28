//! The kernel calls rdedupe needs beyond what std offers: FIDEDUPERANGE,
//! and whether the filesystem has it, FIEMAP, the size of compressed data on
//! btrfs, the filesystem's identity, whether it is on a spinning disk, and
//! fadvise.

use std::ffi::{c_int, c_ulong, c_void};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use linux_raw_sys::btrfs::{
    BTRFS_EXTENT_DATA_KEY, BTRFS_ROOT_SUBVOL_RDONLY, btrfs_file_extent_item,
    btrfs_ioctl_fs_info_args, btrfs_ioctl_get_subvol_info_args, btrfs_ioctl_search_header,
    btrfs_ioctl_search_key,
};
use linux_raw_sys::general::{
    __IncompleteArrayField, BTRFS_SUPER_MAGIC, EXFAT_SUPER_MAGIC, EXT4_SUPER_MAGIC,
    F2FS_SUPER_MAGIC, FILE_DEDUPE_RANGE_DIFFERS, FILE_DEDUPE_RANGE_SAME, FS_NOCOW_FL,
    MSDOS_SUPER_MAGIC, NFS_SUPER_MAGIC, POSIX_FADV_DONTNEED, POSIX_FADV_NOREUSE,
    POSIX_FADV_SEQUENTIAL, POSIX_FADV_WILLNEED, SMB2_SUPER_MAGIC, TMPFS_MAGIC, XFS_SUPER_MAGIC,
    file_dedupe_range, file_dedupe_range_info, fsuuid2, statfs,
};
use linux_raw_sys::ioctl::{
    BTRFS_IOC_FS_INFO, BTRFS_IOC_GET_SUBVOL_INFO, BTRFS_IOC_TREE_SEARCH_V2, FIDEDUPERANGE,
    FIEMAP_EXTENT_DATA_ENCRYPTED, FIEMAP_EXTENT_DATA_INLINE, FIEMAP_EXTENT_DATA_TAIL,
    FIEMAP_EXTENT_DELALLOC, FIEMAP_EXTENT_ENCODED, FIEMAP_EXTENT_LAST, FIEMAP_EXTENT_NOT_ALIGNED,
    FIEMAP_EXTENT_UNKNOWN, FIEMAP_FLAG_SYNC, FS_IOC_FIEMAP, FS_IOC_GETFLAGS,
};

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, arg: *mut c_void) -> c_int;
    fn fstatfs(fd: c_int, buf: *mut statfs) -> c_int;
    fn posix_fadvise(fd: c_int, offset: i64, len: i64, advice: c_int) -> c_int;
}

/// `_IOR(0x15, 0, struct fsuuid2)`, which linux-raw-sys doesn't have.
const FS_IOC_GETFSUUID: c_ulong = 0x8011_1500;

/// Identifies one filesystem. FIDEDUPERANGE works between any two files on
/// the same filesystem, across mounts and btrfs subvolumes. Stays the same
/// across mounts and reboots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FsId(pub [u8; 16]);

/// Which filesystem `file` is on.
pub fn fs_id(file: &File) -> io::Result<FsId> {
    let fd = file.as_raw_fd();
    let mut stat: statfs = unsafe { zeroed() };
    if unsafe { fstatfs(fd, &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }

    // btrfs: ask it for its UUID directly. The generic ways below would give
    // each subvolume an identity of its own.
    if stat.f_type as u32 == BTRFS_SUPER_MAGIC {
        let mut info: btrfs_ioctl_fs_info_args = unsafe { zeroed() };
        if unsafe { ioctl(fd, BTRFS_IOC_FS_INFO as c_ulong, (&raw mut info).cast()) } == 0 {
            return Ok(FsId(info.fsid));
        }
    }

    // Most other filesystems have a UUID, and the kernel will tell. An all
    // zero one would make different filesystems look the same.
    let mut uuid: fsuuid2 = unsafe { zeroed() };
    if unsafe { ioctl(fd, FS_IOC_GETFSUUID, (&raw mut uuid).cast()) } == 0
        && uuid.len == 16
        && uuid.uuid != [0; 16]
    {
        return Ok(FsId(uuid.uuid));
    }

    // Otherwise, the filesystem id statfs gives, plus the filesystem type so
    // it can't be mistaken for a UUID.
    let mut id = [0u8; 16];
    id[0..4].copy_from_slice(&stat.f_fsid.val[0].to_ne_bytes());
    id[4..8].copy_from_slice(&stat.f_fsid.val[1].to_ne_bytes());
    id[8..16].copy_from_slice(&(stat.f_type as u64).to_ne_bytes());
    Ok(FsId(id))
}

/// `ST_RDONLY` in statfs's `f_flags`, which linux-raw-sys doesn't have.
const ST_RDONLY: u64 = 1;

/// Whether `path` is on a read-only mount, where nothing can be deduped.
/// That is a property of the mount, not the filesystem: NixOS, for one,
/// bind mounts /nix/store read-only from the same filesystem as the rest.
pub fn is_read_only(path: &Path) -> io::Result<bool> {
    is_on_read_only_mount(&File::open(path)?)
}

/// Whether `file` is on a read-only mount: see [`is_read_only`].
pub fn is_on_read_only_mount(file: &File) -> io::Result<bool> {
    let mut stat: statfs = unsafe { zeroed() };
    if unsafe { fstatfs(file.as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat.f_flags as u64 & ST_RDONLY != 0)
}

/// Whether `dir` is in a read-only btrfs subvolume, such as a snapshot taken
/// read-only, as snapper and btrbk take them. Nothing in one can be deduped,
/// though the mount it is on is writable. False on any other filesystem.
pub fn is_read_only_subvolume(dir: &Path) -> io::Result<bool> {
    let file = File::open(dir)?;
    let mut stat: statfs = unsafe { zeroed() };
    if unsafe { fstatfs(file.as_raw_fd(), &mut stat) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if stat.f_type as u32 != BTRFS_SUPER_MAGIC {
        return Ok(false);
    }
    // Unlike the subvolume flags ioctl, this one works on any directory in
    // the subvolume, not only its top one.
    let mut info: btrfs_ioctl_get_subvol_info_args = unsafe { zeroed() };
    let request = BTRFS_IOC_GET_SUBVOL_INFO as c_ulong;
    if unsafe { ioctl(file.as_raw_fd(), request, (&raw mut info).cast()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.flags & BTRFS_ROOT_SUBVOL_RDONLY as u64 != 0)
}

/// Whether `file` is set to NOCOW on btrfs, as `chattr +C` does: to be
/// overwritten in place, so that it doesn't fragment. Sharing its data would
/// undo that, as the next write to it has to go elsewhere. btrfs also refuses
/// to dedupe such a file, which has no checksums, against one that has them.
/// False if it can't tell, as on filesystems without such flags.
pub fn is_nocow(file: &File) -> bool {
    // The request's number says it is a long, but the kernel writes an int.
    let mut flags: u32 = 0;
    let request = FS_IOC_GETFLAGS as c_ulong;
    let result = unsafe { ioctl(file.as_raw_fd(), request, (&raw mut flags).cast()) };
    result == 0 && flags & FS_NOCOW_FL != 0
}

/// Whether `dir` is stored on a spinning disk, as the kernel's `rotational`
/// flag for its block device says. True if any of a btrfs filesystem's
/// devices spins. None when it can't tell, such as on network filesystems.
pub fn is_rotational(dir: &Path) -> Option<bool> {
    let file = File::open(dir).ok()?;
    let mut stat: statfs = unsafe { zeroed() };
    if unsafe { fstatfs(file.as_raw_fd(), &mut stat) } < 0 {
        return None;
    }

    // btrfs gives its files a device number of its own, which isn't a block
    // device. sysfs lists the real ones under the filesystem's UUID.
    let devices: Vec<PathBuf> = if stat.f_type as u32 == BTRFS_SUPER_MAGIC {
        let mut info: btrfs_ioctl_fs_info_args = unsafe { zeroed() };
        let request = BTRFS_IOC_FS_INFO as c_ulong;
        if unsafe { ioctl(file.as_raw_fd(), request, (&raw mut info).cast()) } < 0 {
            return None;
        }
        let hex: String = info.fsid.iter().map(|b| format!("{b:02x}")).collect();
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        std::fs::read_dir(format!("/sys/fs/btrfs/{uuid}/devices"))
            .ok()?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<io::Result<_>>()
            .ok()?
    } else {
        let dev = file.metadata().ok()?.dev();
        let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
        let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
        if major == 0 {
            return None;
        }
        vec![format!("/sys/dev/block/{major}:{minor}").into()]
    };
    if devices.is_empty() {
        return None;
    }

    let mut any = false;
    for device in devices {
        // A partition has no queue of its own: its disk, one up, does. The
        // kernel follows the sysfs link before taking the `..`.
        let flag = std::fs::read_to_string(device.join("queue/rotational"))
            .or_else(|_| std::fs::read_to_string(device.join("../queue/rotational")))
            .ok()?;
        any |= flag.trim() == "1";
    }
    Some(any)
}

/// Tells the kernel the file is about to be read once, start to end: read
/// ahead further, and don't let its pages push others out of the page cache
/// (NOREUSE does something since Linux 6.3).
pub fn read_once(file: &File) {
    advise(file, 0, 0, POSIX_FADV_SEQUENTIAL);
    advise(file, 0, 0, POSIX_FADV_NOREUSE);
}

/// Tells the kernel the file's cached pages from `offset` on, `len` bytes of
/// them or all if 0, won't be needed again, so that reading a large tree
/// doesn't push everything else out of the page cache. Dirty pages stay.
pub fn drop_cache(file: &File, offset: u64, len: u64) {
    advise(file, offset, len, POSIX_FADV_DONTNEED);
}

/// Starts reading `len` bytes of the file from `offset` into the page cache,
/// in large requests, without waiting for them. FIDEDUPERANGE compares the
/// two files a page at a time, waiting on each page it doesn't find cached
/// before it asks for the next, with no readahead: on a hard disk that is a
/// small read per round trip.
pub fn prefetch(file: &File, offset: u64, len: u64) {
    // The kernel reads no more for one WILLNEED than the device's readahead
    // window, and quietly ignores the rest of the range: 4 MiB of a 16 MiB
    // one on a btrfs array. So it's asked for in pieces of the kernel's
    // default readahead window, which btrfs and most disks exceed; the block
    // layer merges the adjacent reads again. Where the window was tuned
    // smaller still, the rest of each piece is read a page at a time by
    // FIDEDUPERANGE: slower, never wrong.
    const PIECE: u64 = 128 << 10;
    let end = offset.saturating_add(len);
    let mut piece = offset;
    while piece < end {
        advise(file, piece, PIECE.min(end - piece), POSIX_FADV_WILLNEED);
        piece += PIECE;
    }
}

fn advise(file: &File, offset: u64, len: u64, advice: u32) {
    // Only advice: nothing to do if the kernel doesn't take it.
    let (offset, len) = (offset.min(i64::MAX as u64), len.min(i64::MAX as u64));
    unsafe { posix_fadvise(file.as_raw_fd(), offset as i64, len as i64, advice as c_int) };
}

/// `struct file_dedupe_range` followed by the one `file_dedupe_range_info`
/// it has room for, as the kernel expects them laid out.
#[repr(C)]
struct DedupeRange {
    range: file_dedupe_range,
    info: file_dedupe_range_info,
}

// No padding may sit between the two.
const _: () = assert!(
    size_of::<DedupeRange>()
        == size_of::<file_dedupe_range>() + size_of::<file_dedupe_range_info>()
);

/// Makes `len` bytes of `dest` at `offset` share `source`'s storage at the
/// same offset, if both hold the same bytes there. The kernel compares them
/// itself, with both files locked. Returns false if they differ, in which
/// case nothing was changed.
pub fn dedupe_range(source: &File, dest: &File, offset: u64, len: u64) -> io::Result<bool> {
    let mut args = DedupeRange {
        range: file_dedupe_range {
            src_offset: offset,
            src_length: len,
            dest_count: 1,
            reserved1: 0,
            reserved2: 0,
            info: __IncompleteArrayField::new(),
        },
        info: file_dedupe_range_info {
            dest_fd: dest.as_raw_fd() as i64,
            dest_offset: offset,
            bytes_deduped: 0,
            status: 0,
            reserved: 0,
        },
    };
    let request = FIDEDUPERANGE as c_ulong;
    if unsafe { ioctl(source.as_raw_fd(), request, (&raw mut args).cast()) } < 0 {
        return Err(io::Error::last_os_error());
    }

    // The call succeeds even when deduping into `dest` failed: that failure
    // is in the status, as a negative errno.
    let status = args.info.status;
    if status == FILE_DEDUPE_RANGE_SAME as i32 {
        Ok(true)
    } else if status == FILE_DEDUPE_RANGE_DIFFERS as i32 {
        Ok(false)
    } else if status < 0 {
        Err(io::Error::from_raw_os_error(-status))
    } else {
        Err(io::Error::other(format!("dedupe returned status {status}")))
    }
}

/// `_IOR('X', 126, struct xfs_fsop_geom)`, XFS_IOC_FSGEOMETRY, which
/// linux-raw-sys doesn't have.
const XFS_IOC_FSGEOMETRY: c_ulong = 0x8100_587e;

/// In `xfs_fsop_geom`'s flags: made with reflink, so files can share blocks.
const XFS_FSOP_GEOM_FLAGS_REFLINK: u32 = 1 << 20;

/// `struct xfs_fsop_geom`, of which only the flags are read.
#[repr(C)]
struct XfsFsopGeom {
    _sizes: [u32; 8],
    _blocks: [u64; 4],
    _uuid: [u8; 16],
    _stripe: [u32; 2],
    _version: i32,
    flags: u32,
    _rest: [u8; 160],
}

// The ioctl number holds the struct's size: the kernel refuses any other.
const _: () = assert!(size_of::<XfsFsopGeom>() == 256);

/// Whether the filesystem `dir` is on can dedupe files, going by its type:
/// btrfs always can, XFS only when made with reflink, and the common
/// filesystems that have no FIDEDUPERANGE never can. None for any other
/// filesystem, or if it can't tell. Nothing is written to find out.
pub fn supports_dedupe(dir: &Path) -> Option<bool> {
    let file = File::open(dir).ok()?;
    let mut stat: statfs = unsafe { zeroed() };
    if unsafe { fstatfs(file.as_raw_fd(), &mut stat) } < 0 {
        return None;
    }
    match stat.f_type as u32 {
        BTRFS_SUPER_MAGIC => Some(true),
        XFS_SUPER_MAGIC => {
            let mut geom: XfsFsopGeom = unsafe { zeroed() };
            let request = XFS_IOC_FSGEOMETRY;
            if unsafe { ioctl(file.as_raw_fd(), request, (&raw mut geom).cast()) } < 0 {
                return None;
            }
            Some(geom.flags & XFS_FSOP_GEOM_FLAGS_REFLINK != 0)
        }
        // NFS and SMB can clone files, but not dedupe them.
        EXT4_SUPER_MAGIC | TMPFS_MAGIC | F2FS_SUPER_MAGIC | MSDOS_SUPER_MAGIC
        | EXFAT_SUPER_MAGIC | NFS_SUPER_MAGIC | SMB2_SUPER_MAGIC => Some(false),
        _ => None,
    }
}

/// A stretch of a file's data, and where it is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Extent {
    pub logical: u64,
    pub physical: u64,
    pub length: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct FiemapExtent {
    fe_logical: u64,
    fe_physical: u64,
    fe_length: u64,
    fe_reserved64: [u64; 2],
    fe_flags: u32,
    fe_reserved: [u32; 3],
}

/// `struct fiemap`, with room for this many extents per call.
const FIEMAP_EXTENTS: usize = 128;

#[repr(C)]
struct Fiemap {
    fm_start: u64,
    fm_length: u64,
    fm_flags: u32,
    fm_mapped_extents: u32,
    fm_extent_count: u32,
    fm_reserved: u32,
    extents: [FiemapExtent; FIEMAP_EXTENTS],
}

/// Extents whose physical address says nothing about where the data is.
const NO_ADDRESS: u32 = FIEMAP_EXTENT_UNKNOWN
    | FIEMAP_EXTENT_DELALLOC
    | FIEMAP_EXTENT_DATA_ENCRYPTED
    | FIEMAP_EXTENT_NOT_ALIGNED
    | FIEMAP_EXTENT_DATA_TAIL;

/// Where a file's data is stored, as far as FIEMAP can tell.
#[derive(Debug, PartialEq, Eq)]
pub enum Storage {
    /// In extents, laid out like this.
    Extents(Layout),
    /// Some of it inline in the filesystem's metadata, as btrfs keeps small
    /// files. Data there can't be shared: deduping it does nothing.
    Inline,
    /// Somewhere the kernel can't say, for some of it.
    Unknown,
}

/// The extents a file's data is stored in.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct Layout {
    /// The extents. Two files with the same ones share all their data.
    pub extents: Vec<Extent>,
    /// How many pieces the data is in on disk, as [`fragments`] counts them.
    pub fragments: u64,
    /// The bytes of the file stored as they are.
    pub plain: u64,
    /// The bytes of the file stored compressed: their size in the file, not
    /// the smaller one on disk. For that, see [`compressed_size`].
    pub compressed: u64,
}

/// Where the file's data is stored. Neighbouring extents are merged, as
/// [`merge`] says, so that two files sharing the same storage compare equal.
///
/// Space reserved past the end of the file, as `fallocate --keep-size` does,
/// is left out: it holds none of the file's data, and deduping doesn't touch
/// it. Were it counted, such a file would never look shared.
pub fn extent_map(file: &File) -> io::Result<Storage> {
    let mut pieces = Vec::new();
    let size = file.metadata()?.len();
    for e in fiemap(file, size)? {
        if e.fe_flags & FIEMAP_EXTENT_DATA_INLINE != 0 {
            return Ok(Storage::Inline);
        }
        if e.fe_flags & NO_ADDRESS != 0 {
            return Ok(Storage::Unknown);
        }
        pieces.push(Piece {
            extent: Extent {
                logical: e.fe_logical,
                physical: e.fe_physical,
                // The last one can reach past the end of the file.
                length: e.fe_length.min(size.saturating_sub(e.fe_logical)),
            },
            encoded: e.fe_flags & FIEMAP_EXTENT_ENCODED != 0,
        });
    }
    Ok(Storage::Extents(layout(&pieces)))
}

/// Every extent of the file's first `size` bytes, as FIEMAP reports them,
/// asked for [`FIEMAP_EXTENTS`] at a time.
fn fiemap(file: &File, size: u64) -> io::Result<Vec<FiemapExtent>> {
    let mut all = Vec::new();
    let mut fiemap: Box<Fiemap> = Box::new(unsafe { zeroed() });
    let mut start = 0;
    while start < size {
        // Ask for the extents from `start` on.
        fiemap.fm_start = start;
        fiemap.fm_length = size - start;
        fiemap.fm_flags = FIEMAP_FLAG_SYNC;
        fiemap.fm_extent_count = FIEMAP_EXTENTS as u32;
        let request = FS_IOC_FIEMAP as c_ulong;
        if unsafe { ioctl(file.as_raw_fd(), request, (&raw mut *fiemap).cast()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let returned = &fiemap.extents[..fiemap.fm_mapped_extents as usize];
        all.extend_from_slice(returned);
        match returned.last() {
            Some(last) if last.fe_flags & FIEMAP_EXTENT_LAST == 0 => {
                start = last.fe_logical + last.fe_length;
            }
            _ => break,
        }
    }
    Ok(all)
}

/// One extent of a file as FIEMAP reports it.
#[derive(Debug, Clone, Copy)]
struct Piece {
    extent: Extent,
    /// Stored compressed (or otherwise encoded).
    encoded: bool,
}

/// Sums up the extents FIEMAP reported for a file, given in the order of the
/// file.
fn layout(pieces: &[Piece]) -> Layout {
    let bytes = |encoded: bool| {
        pieces
            .iter()
            .filter(|piece| piece.encoded == encoded)
            .map(|piece| piece.extent.length)
            .sum()
    };
    Layout {
        extents: merge(pieces),
        fragments: fragments(pieces),
        plain: bytes(false),
        compressed: bytes(true),
    }
}

/// The largest a compressed extent of btrfs gets.
const MAX_COMPRESSED: u64 = 128 << 10;

/// How many pieces the data is in on disk: how often reading it start to end
/// has to go elsewhere, and once to get there.
///
/// btrfs compresses at most 128 KiB into one extent, so a compressed file has
/// many, though they may well lie one after the other. FIEMAP doesn't say
/// where a compressed extent ends on disk. The next is taken to follow on from
/// it if it starts no further on than the largest one could end: at worst,
/// that is a gap too small to be worth a seek.
fn fragments(pieces: &[Piece]) -> u64 {
    let jumps = pieces
        .windows(2)
        .filter(|pair| {
            let (last, next) = (pair[0].extent, pair[1].extent.physical);
            let follows_on = if pair[0].encoded {
                (last.physical..=last.physical + MAX_COMPRESSED).contains(&next)
            } else {
                next == last.physical + last.length
            };
            !follows_on
        })
        .count();
    if pieces.is_empty() {
        0
    } else {
        jumps as u64 + 1
    }
}

/// Bytes of results asked of one tree search.
const SEARCH_BUFFER: usize = 64 << 10;

/// `struct btrfs_ioctl_search_args_v2`, with room for the results.
#[repr(C)]
struct TreeSearch {
    key: btrfs_ioctl_search_key,
    buf_size: u64,
    buf: [u8; SEARCH_BUFFER],
}

/// The bytes the file's compressed data takes on disk, read from btrfs's own
/// metadata: nothing else says. Needs root, and fails without it, or on
/// another filesystem. Of an extent the file only uses a part of, the same
/// part of its size is counted.
pub fn compressed_size(file: &File) -> io::Result<u64> {
    let ino = file.metadata()?.ino();
    let mut search: Box<TreeSearch> = Box::new(unsafe { zeroed() });
    let mut total = 0;
    let mut start = 0;
    loop {
        // The file's extents from `start` on, in the subvolume it is in,
        // which is what tree 0 stands for.
        search.key = btrfs_ioctl_search_key {
            min_objectid: ino,
            max_objectid: ino,
            min_type: BTRFS_EXTENT_DATA_KEY,
            max_type: BTRFS_EXTENT_DATA_KEY,
            min_offset: start,
            max_offset: u64::MAX,
            max_transid: u64::MAX,
            nr_items: u32::MAX,
            ..unsafe { zeroed() }
        };
        search.buf_size = SEARCH_BUFFER as u64;
        let request = BTRFS_IOC_TREE_SEARCH_V2 as c_ulong;
        if unsafe { ioctl(file.as_raw_fd(), request, (&raw mut *search).cast()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if search.key.nr_items == 0 {
            return Ok(total);
        }
        // Each result is a header, then as many bytes as it says.
        let mut results = &search.buf[..];
        for _ in 0..search.key.nr_items {
            let header: btrfs_ioctl_search_header = unsafe { read_struct(results)? };
            results = &results[size_of::<btrfs_ioctl_search_header>()..];
            let item = results
                .get(..header.len as usize)
                .ok_or(io::ErrorKind::InvalidData)?;
            results = &results[item.len()..];
            total += compressed_extent_size(item);
            start = header.offset + 1;
        }
    }
}

/// The bytes on disk of a `struct btrfs_file_extent_item`, if it is
/// compressed: 0 if not, or if it is inline, and so cut short.
fn compressed_extent_size(item: &[u8]) -> u64 {
    let Ok(item) = (unsafe { read_struct::<btrfs_file_extent_item>(item) }) else {
        return 0;
    };
    let whole = u64::from_le(item.ram_bytes);
    if item.compression == 0 || whole == 0 {
        return 0;
    }
    let used = u64::from_le(item.num_bytes);
    let on_disk = u64::from_le(item.disk_num_bytes);
    (on_disk as u128 * used as u128 / whole as u128) as u64
}

/// Reads a kernel struct from the start of `bytes`, wherever that is aligned.
///
/// # Safety
///
/// Any bytes must be valid for a `T`, as they are for a struct of plain
/// integers.
unsafe fn read_struct<T: Copy>(bytes: &[u8]) -> io::Result<T> {
    if bytes.len() < size_of::<T>() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(unsafe { bytes.as_ptr().cast::<T>().read_unaligned() })
}

/// Merges extents that follow on from each other into one. A filesystem may
/// report the same storage cut up differently for two files that share it:
/// merged, the two compare equal.
///
/// Two pieces are merged when the second starts in the file where the first
/// ends, and either:
///
/// - starts on disk where the first ends, or
/// - both are compressed, at the same address. A compressed extent is
///   reported at the start of its compressed data, whichever part of it the
///   file refers to. Deduping in chunks can cut a file's reference to one in
///   two, and the two halves then show the same address.
fn merge(pieces: &[Piece]) -> Vec<Extent> {
    let mut merged: Vec<Extent> = Vec::new();
    let mut last_encoded = false;
    for piece in pieces {
        let next = piece.extent;
        match merged.last_mut() {
            Some(last)
                if last.logical + last.length == next.logical
                    && (last.physical + last.length == next.physical
                        || (piece.encoded && last_encoded && last.physical == next.physical)) =>
            {
                last.length += next.length;
            }
            _ => merged.push(next),
        }
        last_encoded = piece.encoded;
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn piece(logical: u64, physical: u64, length: u64, encoded: bool) -> Piece {
        Piece {
            extent: Extent {
                logical,
                physical,
                length,
            },
            encoded,
        }
    }

    fn extent(logical: u64, physical: u64, length: u64) -> Extent {
        Extent {
            logical,
            physical,
            length,
        }
    }

    #[test]
    fn contiguous_extents_are_merged() {
        let pieces = [piece(0, 100, 10, false), piece(10, 110, 5, false)];
        assert_eq!(merge(&pieces), [extent(0, 100, 15)]);
    }

    #[test]
    fn extents_apart_on_disk_or_in_the_file_are_not_merged() {
        let apart_on_disk = [piece(0, 100, 10, false), piece(10, 200, 5, false)];
        assert_eq!(merge(&apart_on_disk).len(), 2);
        let apart_in_file = [piece(0, 100, 10, false), piece(20, 110, 5, false)];
        assert_eq!(merge(&apart_in_file).len(), 2);
    }

    #[test]
    fn a_compressed_extent_cut_in_two_is_merged() {
        let cut = [piece(0, 100, 16, true), piece(16, 100, 16, true)];
        assert_eq!(merge(&cut), [extent(0, 100, 32)]);
    }

    #[test]
    fn only_compressed_halves_at_one_address_are_merged() {
        let plain = [piece(0, 100, 16, false), piece(16, 100, 16, false)];
        assert_eq!(merge(&plain).len(), 2);
        let mixed = [piece(0, 100, 16, false), piece(16, 100, 16, true)];
        assert_eq!(merge(&mixed).len(), 2);
    }

    #[test]
    fn a_layout_tells_plain_and_compressed_data_apart() {
        let layout = layout(&[piece(0, 100, 16, true), piece(16, 1 << 20, 5, false)]);
        assert_eq!((layout.compressed, layout.plain), (16, 5));
        assert_eq!(layout.fragments, 2);
    }

    #[test]
    fn fragments_are_counted_by_jumps_on_disk() {
        assert_eq!(fragments(&[]), 0);
        assert_eq!(fragments(&[piece(0, 100, 10, false)]), 1);
        // Contiguous on disk, with a hole in the file.
        let hole = [piece(0, 100, 10, false), piece(50, 110, 5, false)];
        assert_eq!(fragments(&hole), 1);
        let forward = [piece(0, 100, 10, false), piece(10, 200, 5, false)];
        assert_eq!(fragments(&forward), 2);
        let backward = [piece(0, 100, 10, false), piece(10, 50, 5, false)];
        assert_eq!(fragments(&backward), 2);
    }

    #[test]
    fn compressed_extents_after_each_other_are_one_fragment() {
        const LEN: u64 = MAX_COMPRESSED;
        // Each compressed to a quarter, then one cut in two, then the rest.
        let packed = [
            piece(0, LEN, LEN, true),
            piece(LEN, LEN + LEN / 4, LEN / 2, true),
            piece(LEN + LEN / 2, LEN + LEN / 4, LEN / 2, true),
            piece(2 * LEN, LEN + LEN / 2, LEN, true),
        ];
        assert_eq!(fragments(&packed), 1);
        let backward = [piece(0, 9 * LEN, LEN, true), piece(LEN, LEN, LEN, true)];
        assert_eq!(fragments(&backward), 2);
        let far = [piece(0, LEN, LEN, true), piece(LEN, 3 * LEN, LEN, true)];
        assert_eq!(fragments(&far), 2);
    }

    #[test]
    fn the_size_of_a_compressed_extent() {
        let item = |compression: u8, used: u64| {
            let mut item = vec![0u8; size_of::<btrfs_file_extent_item>()];
            item[8..16].copy_from_slice(&131072u64.to_le_bytes()); // ram_bytes
            item[16] = compression;
            item[29..37].copy_from_slice(&40960u64.to_le_bytes()); // disk_num_bytes
            item[45..53].copy_from_slice(&used.to_le_bytes()); // num_bytes
            item
        };
        assert_eq!(compressed_extent_size(&item(3, 131072)), 40960);
        assert_eq!(compressed_extent_size(&item(3, 65536)), 20480);
        assert_eq!(compressed_extent_size(&item(0, 131072)), 0);
        assert_eq!(compressed_extent_size(&item(3, 131072)[..30]), 0);
    }

    #[test]
    fn getfsuuid_request_number() {
        let read = 2 << 30;
        let size = (size_of::<fsuuid2>() as c_ulong) << 16;
        let kind = 0x15 << 8;
        assert_eq!(FS_IOC_GETFSUUID, read | size | kind);
    }
}
