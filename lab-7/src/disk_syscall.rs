//! Lab 7 磁盘系统调用：把用户态请求转发给内核里唯一的 `FileSystem`。
//!
//! 文件系统本身不是线程安全的：缓冲链与 vitio 队列都只有一份。双核上可能
//! 同时有两个进程发起磁盘请求，而请求过程中又要 `wfi` 等设备完成，不能把
//! 自旋锁跨过等待，因此这里用睡眠锁串行化整条磁盘路径。

use core::cell::UnsafeCell;

use crate::{sleep_lock::SleepLock, user_access, virtio::VirtioBlock};
use lab7_disk::buffer::N_BUFFER;
use lab7_disk::fs::FileSystem;
use lab7_disk::layout::BLOCK_SIZE;

pub const SYS_ALLOC_BLOCK: usize = 14;
pub const SYS_FREE_BLOCK: usize = 15;
pub const SYS_ALLOC_INODE: usize = 16;
pub const SYS_FREE_INODE: usize = 17;
pub const SYS_SHOW_BITMAP: usize = 18;
pub const SYS_GET_BLOCK: usize = 19;
pub const SYS_READ_BLOCK: usize = 20;
pub const SYS_WRITE_BLOCK: usize = 21;
pub const SYS_PUT_BLOCK: usize = 22;
pub const SYS_SHOW_BUFFER: usize = 23;
pub const SYS_FLUSH_BUFFER: usize = 24;

/// `FileSystem` 含 8 页缓冲，放在静态区；访问前必须先拿 `FS_LOCK`。
struct FsCell(UnsafeCell<Option<FileSystem<VirtioBlock>>>);
unsafe impl Sync for FsCell {}
static FS: FsCell = FsCell(UnsafeCell::new(None));
static FS_LOCK: SleepLock = SleepLock::new();

/// 由 hart 0 在根进程可调度之前安装；之后只读这一处静态变量。
pub fn install(fs: FileSystem<VirtioBlock>) {
    unsafe { *FS.0.get() = Some(fs) };
}

/// 用户拿到的句柄是 `节点下标 + 1`，因此 0 一律表示无效。
fn valid_handle(raw: usize) -> Result<usize, ()> {
    if raw == 0 || raw > N_BUFFER {
        Err(())
    } else {
        Ok(raw - 1)
    }
}

/// 块号先做 `usize -> u32` 的检查，避免高位被悄悄截断。
fn block_number(raw: usize) -> Result<u32, ()> {
    u32::try_from(raw).map_err(|_| ())
}

pub fn dispatch(number: usize, a0: usize, a1: usize) -> isize {
    FS_LOCK.acquire();
    let result = unsafe { (*FS.0.get()).as_mut().ok_or(()) }
        .and_then(|fs| dispatch_inner(fs, number, a0, a1));
    FS_LOCK.release();
    result.map(|value| value as isize).unwrap_or(-1)
}

fn dispatch_inner(
    fs: &mut FileSystem<VirtioBlock>,
    number: usize,
    a0: usize,
    a1: usize,
) -> Result<usize, ()> {
    match number {
        SYS_ALLOC_BLOCK => fs.alloc_block().map(|v| v as usize).map_err(|_| ()),
        SYS_FREE_BLOCK => fs.free_block(block_number(a0)?).map(|_| 0).map_err(|_| ()),
        SYS_ALLOC_INODE => fs.alloc_inode().map(|v| v as usize).map_err(|_| ()),
        SYS_FREE_INODE => fs.free_inode(block_number(a0)?).map(|_| 0).map_err(|_| ()),
        SYS_SHOW_BITMAP => match a0 {
            // 0 表示数据块位图，1 表示 inode 位图。
            0 | 1 => fs
                .count_allocated(a0 == 0)
                .map(|v| v as usize)
                .map_err(|_| ()),
            _ => Err(()),
        },
        SYS_GET_BLOCK => fs
            .get_block(block_number(a0)?)
            .map(|v| v + 1)
            .map_err(|_| ()),
        SYS_READ_BLOCK => {
            let handle = valid_handle(a0)?;
            let source = fs.block_data(handle).map_err(|_| ())?;
            user_access::copy_to_user(a1, source).map_err(|_| ())?;
            Ok(0)
        }
        SYS_WRITE_BLOCK => {
            let handle = valid_handle(a0)?;
            let mut data = [0u8; BLOCK_SIZE];
            user_access::copy_from_user(a1, &mut data).map_err(|_| ())?;
            fs.block_data_mut(handle)
                .map_err(|_| ())?
                .copy_from_slice(&data);
            fs.write_block(handle).map_err(|_| ())?;
            Ok(0)
        }
        SYS_PUT_BLOCK => fs.put_block(valid_handle(a0)?).map(|_| 0).map_err(|_| ()),
        SYS_SHOW_BUFFER => {
            let mut active = [0; N_BUFFER];
            let mut inactive = [0; N_BUFFER];
            let (a, b) = fs.buffer_orders(&mut active, &mut inactive);
            // 高 16 位是 active 节点数，低 16 位是 inactive 节点数。
            Ok((a << 16) | b)
        }
        SYS_FLUSH_BUFFER => Ok(fs.flush_buffers(a0)),
        _ => Err(()),
    }
}
