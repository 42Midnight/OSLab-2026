//! 块缓冲：把同一个磁盘块的多次访问合并到内存中的一份副本上。
//!
//! 缓冲只做最少的簿记，不做替换算法：8 个缓冲节点用双向链表分成
//! active（`ref > 0`，正被持有）与 inactive（`ref == 0`，可回收）两条链。
//! 数据页另外放在一个固定大小的页池里，只有真正要读写的节点才占用页，
//! 页被释放后再次命中同一块时必须重新读盘。

use crate::block::{BlockDevice, DiskError};
use crate::layout::BLOCK_SIZE;

/// 缓冲节点数，与实验指导书一致。
pub const N_BUFFER: usize = 8;
/// 未使用的缓冲节点用全 1 的块号标记。
pub const BLOCK_NUM_UNUSED: u32 = u32::MAX;

/// 两条链表的哨兵：active 链头与 inactive 链头。
const ACTIVE_HEAD: usize = N_BUFFER;
const INACTIVE_HEAD: usize = N_BUFFER + 1;
const NODE_COUNT: usize = N_BUFFER + 2;

/// 缓冲句柄就是节点下标；越界句柄一律视为无效。
pub type BufferHandle = usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferError {
    /// 下层块设备读写出错。
    Disk(DiskError),
    /// inactive 链上一个可回收节点都没有。
    NoBuffer,
    /// 节点当前没有数据页（例如页已被 `flush_inactive_pages` 回收）。
    NoPage,
    /// 句柄越界。
    InvalidHandle,
    /// 句柄合法，但该节点此刻没有被任何调用者持有。
    NotHeld,
}

impl From<DiskError> for BufferError {
    fn from(value: DiskError) -> Self {
        Self::Disk(value)
    }
}

/// 每个缓冲节点的元数据；数据本身在 `PagePool` 里。
#[derive(Clone, Copy)]
struct BufferMeta {
    block_num: u32,
    refs: u32,
    /// `Some(slot)` 表示该节点当前占用页池的第 `slot` 页。
    page: Option<usize>,
    active: bool,
}

impl BufferMeta {
    const EMPTY: Self = Self {
        block_num: BLOCK_NUM_UNUSED,
        refs: 0,
        page: None,
        active: false,
    };
}

/// 固定 8 页的数据页池；页的分配与释放只由 `BufferCache` 调用。
struct PagePool {
    pages: [[u8; BLOCK_SIZE]; N_BUFFER],
    used: [bool; N_BUFFER],
}

impl PagePool {
    const fn new() -> Self {
        Self {
            pages: [[0; BLOCK_SIZE]; N_BUFFER],
            used: [false; N_BUFFER],
        }
    }

    fn alloc(&mut self) -> Option<usize> {
        for slot in 0..N_BUFFER {
            if !self.used[slot] {
                self.used[slot] = true;
                self.pages[slot].fill(0);
                return Some(slot);
            }
        }
        None
    }

    fn free(&mut self, slot: usize) {
        self.pages[slot].fill(0);
        self.used[slot] = false;
    }
}

pub struct BufferCache<D: BlockDevice> {
    device: D,
    meta: [BufferMeta; N_BUFFER],
    next: [usize; NODE_COUNT],
    prev: [usize; NODE_COUNT],
    pages: PagePool,
    disk_reads: u32,
    disk_writes: u32,
}

impl<D: BlockDevice> BufferCache<D> {
    pub fn new(device: D) -> Self {
        let mut cache = Self {
            device,
            meta: [BufferMeta::EMPTY; N_BUFFER],
            next: [0; NODE_COUNT],
            prev: [0; NODE_COUNT],
            pages: PagePool::new(),
            disk_reads: 0,
            disk_writes: 0,
        };
        // active 链初始为空：哨兵自己指向自己。
        cache.next[ACTIVE_HEAD] = ACTIVE_HEAD;
        cache.prev[ACTIVE_HEAD] = ACTIVE_HEAD;
        // inactive 链初始串起全部 8 个节点，全部可回收。
        cache.next[INACTIVE_HEAD] = 0;
        cache.prev[INACTIVE_HEAD] = N_BUFFER - 1;
        for node in 0..N_BUFFER {
            cache.prev[node] = if node == 0 { INACTIVE_HEAD } else { node - 1 };
            cache.next[node] = if node + 1 == N_BUFFER {
                INACTIVE_HEAD
            } else {
                node + 1
            };
        }
        cache
    }

    fn detach(&mut self, node: usize) {
        let prev = self.prev[node];
        let next = self.next[node];
        self.next[prev] = next;
        self.prev[next] = prev;
    }

    fn insert_after(&mut self, head: usize, node: usize) {
        let next = self.next[head];
        self.next[head] = node;
        self.prev[node] = head;
        self.next[node] = next;
        self.prev[next] = node;
    }

    fn insert_before(&mut self, head: usize, node: usize) {
        let prev = self.prev[head];
        self.next[prev] = node;
        self.prev[node] = prev;
        self.next[node] = head;
        self.prev[head] = node;
    }

    fn find(&self, head: usize, block_num: u32) -> Option<usize> {
        let mut node = self.next[head];
        while node != head {
            if self.meta[node].block_num == block_num {
                return Some(node);
            }
            node = self.next[node];
        }
        None
    }

    /// 保证节点有数据页：没有页就分配一页并从磁盘读入该块。
    fn ensure_page_and_read(&mut self, node: usize) -> Result<(), BufferError> {
        if self.meta[node].page.is_some() {
            return Ok(());
        }
        let page = self.pages.alloc().ok_or(BufferError::NoPage)?;
        self.meta[node].page = Some(page);
        let block = self.meta[node].block_num;
        self.device.read_block(block, &mut self.pages.pages[page])?;
        self.disk_reads += 1;
        Ok(())
    }

    /// 取得一个块：同块唯一；命中不读盘；复用槽位必须装入新块号并重新读盘。
    pub fn get(&mut self, block_num: u32) -> Result<BufferHandle, BufferError> {
        // 已被持有：引用计数加一，并移到 active 链头。
        if let Some(node) = self.find(ACTIVE_HEAD, block_num) {
            self.meta[node].refs += 1;
            self.detach(node);
            self.insert_after(ACTIVE_HEAD, node);
            return Ok(node);
        }

        // 曾被读入、当前无人持有：直接复用同一节点，有页就不必再读盘。
        if let Some(node) = self.find(INACTIVE_HEAD, block_num) {
            self.detach(node);
            self.meta[node].active = true;
            self.meta[node].refs = 1;
            self.insert_after(ACTIVE_HEAD, node);
            self.ensure_page_and_read(node)?;
            return Ok(node);
        }

        // 全新块：取 inactive 链尾（最久未使用）的节点改写块号。
        let node = self.prev[INACTIVE_HEAD];
        if node == INACTIVE_HEAD {
            return Err(BufferError::NoBuffer);
        }
        self.detach(node);
        self.meta[node].block_num = block_num;
        self.meta[node].active = true;
        self.meta[node].refs = 1;
        self.insert_before(ACTIVE_HEAD, node);
        if let Some(page) = self.meta[node].page {
            // 槽位还留着旧块的数据，必须覆盖成新块的内容。
            self.device
                .read_block(block_num, &mut self.pages.pages[page])?;
            self.disk_reads += 1;
        } else {
            self.ensure_page_and_read(node)?;
        }
        Ok(node)
    }

    /// 释放一次持有；引用归零后节点回到 inactive 链头。
    pub fn put(&mut self, handle: BufferHandle) -> Result<(), BufferError> {
        self.validate_held(handle)?;
        self.meta[handle].refs -= 1;
        if self.meta[handle].refs == 0 {
            self.detach(handle);
            self.meta[handle].active = false;
            self.insert_after(INACTIVE_HEAD, handle);
        }
        Ok(())
    }

    pub fn data(&self, handle: BufferHandle) -> Result<&[u8; BLOCK_SIZE], BufferError> {
        self.validate_held(handle)?;
        let page = self.meta[handle].page.ok_or(BufferError::NoPage)?;
        Ok(&self.pages.pages[page])
    }

    pub fn data_mut(&mut self, handle: BufferHandle) -> Result<&mut [u8; BLOCK_SIZE], BufferError> {
        self.validate_held(handle)?;
        let page = self.meta[handle].page.ok_or(BufferError::NoPage)?;
        Ok(&mut self.pages.pages[page])
    }

    /// 把缓冲里的内容写回磁盘；只改内存不调用本函数不会落盘。
    pub fn write(&mut self, handle: BufferHandle) -> Result<(), BufferError> {
        self.validate_held(handle)?;
        let page = self.meta[handle].page.ok_or(BufferError::NoPage)?;
        let block = self.meta[handle].block_num;
        self.device.write_block(block, &self.pages.pages[page])?;
        self.disk_writes += 1;
        Ok(())
    }

    /// 回收 inactive 链上的数据页，最多回收 `count` 页；返回实际回收数。
    pub fn flush_inactive_pages(&mut self, count: usize) -> usize {
        let mut freed = 0;
        let mut node = self.prev[INACTIVE_HEAD];
        while node != INACTIVE_HEAD && freed < count {
            let previous = self.prev[node];
            if let Some(page) = self.meta[node].page.take() {
                self.pages.free(page);
                freed += 1;
            }
            node = previous;
        }
        freed
    }

    pub fn block_num(&self, handle: BufferHandle) -> Result<u32, BufferError> {
        self.validate_held(handle)?;
        Ok(self.meta[handle].block_num)
    }

    pub fn refs(&self, handle: BufferHandle) -> Result<u32, BufferError> {
        if handle >= N_BUFFER {
            return Err(BufferError::InvalidHandle);
        }
        Ok(self.meta[handle].refs)
    }

    /// 把 active 链上的块号按链头到链尾复制出来，供自检统计。
    pub fn active_order(&self, out: &mut [u32; N_BUFFER]) -> usize {
        self.list_order(ACTIVE_HEAD, out)
    }

    /// 把 inactive 链上的块号按链头到链尾复制出来，供自检统计。
    pub fn inactive_order(&self, out: &mut [u32; N_BUFFER]) -> usize {
        self.list_order(INACTIVE_HEAD, out)
    }

    pub fn io_counts(&self) -> (u32, u32) {
        (self.disk_reads, self.disk_writes)
    }

    pub fn into_device(self) -> D {
        self.device
    }

    fn list_order(&self, head: usize, out: &mut [u32; N_BUFFER]) -> usize {
        let mut count = 0;
        let mut node = self.next[head];
        while node != head {
            out[count] = self.meta[node].block_num;
            count += 1;
            node = self.next[node];
        }
        count
    }

    fn validate_held(&self, handle: BufferHandle) -> Result<(), BufferError> {
        if handle >= N_BUFFER {
            return Err(BufferError::InvalidHandle);
        }
        if !self.meta[handle].active || self.meta[handle].refs == 0 {
            return Err(BufferError::NotHeld);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;
    use std::vec::Vec;

    struct MemoryDisk {
        blocks: Vec<[u8; BLOCK_SIZE]>,
    }

    impl MemoryDisk {
        fn new(count: usize) -> Self {
            Self {
                blocks: vec![[0; BLOCK_SIZE]; count],
            }
        }
    }

    impl BlockDevice for MemoryDisk {
        fn read_block(&mut self, block: u32, data: &mut [u8; BLOCK_SIZE]) -> Result<(), DiskError> {
            *data = *self
                .blocks
                .get(block as usize)
                .ok_or(DiskError::OutOfRange)?;
            Ok(())
        }

        fn write_block(&mut self, block: u32, data: &[u8; BLOCK_SIZE]) -> Result<(), DiskError> {
            *self
                .blocks
                .get_mut(block as usize)
                .ok_or(DiskError::OutOfRange)? = *data;
            Ok(())
        }
    }

    #[test]
    fn active_and_inactive_lists_follow_lab_lru_rules() {
        let mut cache = BufferCache::new(MemoryDisk::new(32));
        let h1 = cache.get(10).unwrap();
        let h2 = cache.get(11).unwrap();
        let h3 = cache.get(12).unwrap();
        let mut order = [0; N_BUFFER];
        assert_eq!(cache.active_order(&mut order), 3);
        assert_eq!(&order[..3], &[10, 11, 12]);

        cache.put(h2).unwrap();
        cache.put(h1).unwrap();
        assert_eq!(cache.inactive_order(&mut order), 7);
        assert_eq!(&order[..2], &[10, 11]);

        let h2_again = cache.get(11).unwrap();
        assert_eq!(h2, h2_again);
        assert_eq!(cache.refs(h2_again), Ok(1));
        assert_eq!(cache.active_order(&mut order), 2);
        assert_eq!(&order[..2], &[11, 12]);
        assert_eq!(cache.io_counts().0, 3);
        cache.put(h2_again).unwrap();
        cache.put(h3).unwrap();
        assert_eq!(cache.flush_inactive_pages(3), 3);
    }

    #[test]
    fn same_block_shares_one_buffer() {
        let mut cache = BufferCache::new(MemoryDisk::new(32));
        let first = cache.get(3).unwrap();
        let second = cache.get(3).unwrap();
        assert_eq!(first, second);
        assert_eq!(cache.refs(first), Ok(2));
        cache.data_mut(first).unwrap()[0] = 0x5a;
        assert_eq!(cache.data(second).unwrap()[0], 0x5a);
        assert_eq!(cache.io_counts(), (1, 0));
        cache.put(first).unwrap();
        cache.put(second).unwrap();
        assert_eq!(cache.refs(first), Ok(0));
    }

    #[test]
    fn write_flush_and_read_round_trip_uses_device() {
        let mut cache = BufferCache::new(MemoryDisk::new(32));
        let handle = cache.get(7).unwrap();
        cache.data_mut(handle).unwrap()[..8].copy_from_slice(b"ABCDEFGH");
        cache.write(handle).unwrap();
        cache.put(handle).unwrap();
        assert_eq!(cache.flush_inactive_pages(N_BUFFER), 1);
        let handle = cache.get(7).unwrap();
        assert_eq!(&cache.data(handle).unwrap()[..8], b"ABCDEFGH");
        assert_eq!(cache.io_counts(), (2, 1));
    }

    #[test]
    fn reusing_a_buffer_loads_the_new_block() {
        let mut disk = MemoryDisk::new(N_BUFFER + 1);
        for (i, block) in disk.blocks.iter_mut().enumerate() {
            block[0] = i as u8;
        }
        let mut cache = BufferCache::new(disk);
        for block in 0..N_BUFFER as u32 {
            let handle = cache.get(block).unwrap();
            assert_eq!(cache.data(handle).unwrap()[0], block as u8);
            cache.put(handle).unwrap();
        }
        let handle = cache.get(N_BUFFER as u32).unwrap();
        assert_eq!(cache.data(handle).unwrap()[0], N_BUFFER as u8);
        cache.put(handle).unwrap();
    }

    #[test]
    fn invalid_and_unheld_handles_are_rejected() {
        let mut cache = BufferCache::new(MemoryDisk::new(32));
        assert_eq!(cache.put(N_BUFFER), Err(BufferError::InvalidHandle));
        assert_eq!(cache.data(N_BUFFER + 3), Err(BufferError::InvalidHandle));
        assert_eq!(cache.put(0), Err(BufferError::NotHeld));
    }
}
