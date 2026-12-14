//! 最小文件系统：超级块 + 两块位图 + 数据区，不实现目录与 inode 内容。
//!
//! 磁盘布局由 [`SuperBlock`] 决定：超级块在第 0 块，随后依次是 inode 位图、
//! inode 区、数据块位图和数据区。分配与释放都直接改位图并立即写回，
//! 因此重新打开磁盘（甚至重启内核）后分配状态仍然一致。

use crate::block::BlockDevice;
use crate::buffer::{BufferCache, BufferError, BufferHandle, N_BUFFER};
use crate::layout::{SuperBlock, BITS_PER_BLOCK, BLOCK_SIZE};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FsError {
    /// 块缓冲层报错。
    Buffer(BufferError),
    /// 第 0 块不是合法的超级块。
    InvalidSuperBlock,
    /// 位图里已经没有空闲项。
    NoSpace,
    /// 块号 / inode 号越界。
    OutOfRange,
    /// 释放了一个本来就空闲的项。
    AlreadyFree,
}

impl From<BufferError> for FsError {
    fn from(value: BufferError) -> Self {
        Self::Buffer(value)
    }
}

pub struct FileSystem<D: BlockDevice> {
    superblock: SuperBlock,
    cache: BufferCache<D>,
}

impl<D: BlockDevice> FileSystem<D> {
    /// 打开磁盘：读第 0 块并校验超级块，之后所有访问都经过缓冲层。
    pub fn open(device: D) -> Result<Self, FsError> {
        let mut cache = BufferCache::new(device);
        let handle = cache.get(0)?;
        let superblock = SuperBlock::decode(cache.data(handle)?);
        cache.put(handle)?;
        if !superblock.validate() {
            return Err(FsError::InvalidSuperBlock);
        }
        Ok(Self { superblock, cache })
    }

    pub fn superblock(&self) -> SuperBlock {
        self.superblock
    }

    /// 分配一个数据块，返回全局块号（含数据区起始偏移）。
    pub fn alloc_block(&mut self) -> Result<u32, FsError> {
        self.alloc_bitmap(
            self.superblock.data_bitmap_firstblock,
            self.superblock.data_bitmap_blocks,
            self.superblock.data_blocks,
            self.superblock.data_firstblock,
        )
    }

    /// 分配一个 inode，返回 inode 号（从 0 开始）。
    pub fn alloc_inode(&mut self) -> Result<u32, FsError> {
        self.alloc_bitmap(
            self.superblock.inode_bitmap_firstblock,
            self.superblock.inode_bitmap_blocks,
            self.superblock.total_inodes,
            0,
        )
    }

    pub fn free_block(&mut self, block_num: u32) -> Result<(), FsError> {
        if block_num < self.superblock.data_firstblock
            || block_num >= self.superblock.data_firstblock + self.superblock.data_blocks
        {
            return Err(FsError::OutOfRange);
        }
        self.free_bitmap(
            self.superblock.data_bitmap_firstblock,
            block_num - self.superblock.data_firstblock,
            self.superblock.data_blocks,
        )
    }

    pub fn free_inode(&mut self, inode_num: u32) -> Result<(), FsError> {
        if inode_num >= self.superblock.total_inodes {
            return Err(FsError::OutOfRange);
        }
        self.free_bitmap(
            self.superblock.inode_bitmap_firstblock,
            inode_num,
            self.superblock.total_inodes,
        )
    }

    /// 取得一个块的缓冲句柄；块号必须落在整块磁盘范围内。
    pub fn get_block(&mut self, block_num: u32) -> Result<BufferHandle, FsError> {
        if block_num >= self.superblock.total_blocks {
            return Err(FsError::OutOfRange);
        }
        Ok(self.cache.get(block_num)?)
    }

    pub fn put_block(&mut self, handle: BufferHandle) -> Result<(), FsError> {
        Ok(self.cache.put(handle)?)
    }

    pub fn block_data(&self, handle: BufferHandle) -> Result<&[u8; BLOCK_SIZE], FsError> {
        Ok(self.cache.data(handle)?)
    }

    pub fn block_data_mut(
        &mut self,
        handle: BufferHandle,
    ) -> Result<&mut [u8; BLOCK_SIZE], FsError> {
        Ok(self.cache.data_mut(handle)?)
    }

    /// 把缓冲内容写回磁盘（显式落盘，不是 `put` 的副作用）。
    pub fn write_block(&mut self, handle: BufferHandle) -> Result<(), FsError> {
        Ok(self.cache.write(handle)?)
    }

    /// 回收若干 inactive 缓冲的数据页；返回实际回收的页数。
    pub fn flush_buffers(&mut self, count: usize) -> usize {
        self.cache.flush_inactive_pages(count)
    }

    pub fn buffer_orders(
        &self,
        active: &mut [u32; N_BUFFER],
        inactive: &mut [u32; N_BUFFER],
    ) -> (usize, usize) {
        (
            self.cache.active_order(active),
            self.cache.inactive_order(inactive),
        )
    }

    /// 统计某张位图里已置位的项数；`data_bitmap` 为真时统计数据块位图。
    pub fn count_allocated(&mut self, data_bitmap: bool) -> Result<u32, FsError> {
        let (first, blocks, total) = if data_bitmap {
            (
                self.superblock.data_bitmap_firstblock,
                self.superblock.data_bitmap_blocks,
                self.superblock.data_blocks,
            )
        } else {
            (
                self.superblock.inode_bitmap_firstblock,
                self.superblock.inode_bitmap_blocks,
                self.superblock.total_inodes,
            )
        };
        let mut seen = 0;
        let mut count = 0;
        for offset in 0..blocks {
            // 最后一块位图可能只用到前 valid 位，尾部残留位不算数。
            let valid = (total - seen).min(BITS_PER_BLOCK);
            let handle = self.cache.get(first + offset)?;
            let bytes = self.cache.data(handle)?;
            for bit in 0..valid {
                if bytes[(bit / 8) as usize] & (1 << (bit % 8)) != 0 {
                    count += 1;
                }
            }
            self.cache.put(handle)?;
            seen += valid;
        }
        Ok(count)
    }

    pub fn into_device(self) -> D {
        self.cache.into_device()
    }

    /// 在一张位图上找第一个 0 位并置 1；返回 `global_base + 位号`。
    fn alloc_bitmap(
        &mut self,
        first_block: u32,
        bitmap_blocks: u32,
        total_bits: u32,
        global_base: u32,
    ) -> Result<u32, FsError> {
        let mut scanned = 0;
        for offset in 0..bitmap_blocks {
            let valid = (total_bits - scanned).min(BITS_PER_BLOCK);
            let handle = self.cache.get(first_block + offset)?;
            let found = {
                let bytes = self.cache.data_mut(handle)?;
                let mut found = None;
                for bit in 0..valid {
                    let byte = (bit / 8) as usize;
                    let mask = 1_u8 << (bit % 8);
                    if bytes[byte] & mask == 0 {
                        bytes[byte] |= mask;
                        found = Some(bit);
                        break;
                    }
                }
                found
            };
            if let Some(bit) = found {
                self.cache.write(handle)?;
                self.cache.put(handle)?;
                return Ok(global_base + scanned + bit);
            }
            self.cache.put(handle)?;
            scanned += valid;
        }
        Err(FsError::NoSpace)
    }

    /// 清掉一位；本来就空闲时报 `AlreadyFree`，防止重复释放。
    fn free_bitmap(
        &mut self,
        first_block: u32,
        index: u32,
        total_bits: u32,
    ) -> Result<(), FsError> {
        if index >= total_bits {
            return Err(FsError::OutOfRange);
        }
        let bitmap_block = first_block + index / BITS_PER_BLOCK;
        let local_bit = index % BITS_PER_BLOCK;
        let handle = self.cache.get(bitmap_block)?;
        let was_set = {
            let bytes = self.cache.data_mut(handle)?;
            let byte = (local_bit / 8) as usize;
            let mask = 1_u8 << (local_bit % 8);
            let was_set = bytes[byte] & mask != 0;
            if was_set {
                bytes[byte] &= !mask;
            }
            was_set
        };
        if !was_set {
            self.cache.put(handle)?;
            return Err(FsError::AlreadyFree);
        }
        self.cache.write(handle)?;
        self.cache.put(handle)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::DiskError;
    use crate::layout::SuperBlock;
    use std::collections::BTreeMap;

    /// 只保存被写过的块的稀疏内存盘，便于验证“重新打开后仍在”。
    struct SparseDisk {
        total: u32,
        blocks: BTreeMap<u32, [u8; BLOCK_SIZE]>,
    }

    impl SparseDisk {
        fn formatted(sb: SuperBlock) -> Self {
            let mut first = [0; BLOCK_SIZE];
            sb.encode(&mut first);
            let mut blocks = BTreeMap::new();
            blocks.insert(0, first);
            Self {
                total: sb.total_blocks,
                blocks,
            }
        }
    }

    impl BlockDevice for SparseDisk {
        fn read_block(&mut self, block: u32, data: &mut [u8; BLOCK_SIZE]) -> Result<(), DiskError> {
            if block >= self.total {
                return Err(DiskError::OutOfRange);
            }
            *data = self.blocks.get(&block).copied().unwrap_or([0; BLOCK_SIZE]);
            Ok(())
        }

        fn write_block(&mut self, block: u32, data: &[u8; BLOCK_SIZE]) -> Result<(), DiskError> {
            if block >= self.total {
                return Err(DiskError::OutOfRange);
            }
            self.blocks.insert(block, *data);
            Ok(())
        }
    }

    #[test]
    fn bitmap_crosses_block_boundary_and_reuses_freed_item() {
        let sb = SuperBlock::new(BITS_PER_BLOCK + 3, BITS_PER_BLOCK + 5);
        let mut fs = FileSystem::open(SparseDisk::formatted(sb)).unwrap();
        for expected in 0..=BITS_PER_BLOCK {
            assert_eq!(fs.alloc_inode().unwrap(), expected);
        }
        fs.free_inode(BITS_PER_BLOCK).unwrap();
        assert_eq!(fs.alloc_inode().unwrap(), BITS_PER_BLOCK);
        assert_eq!(fs.free_inode(sb.total_inodes), Err(FsError::OutOfRange));
    }

    #[test]
    fn allocation_is_persistent_and_rejects_double_free() {
        let sb = SuperBlock::new(32, 64);
        let disk = SparseDisk::formatted(sb);
        let mut fs = FileSystem::open(disk).unwrap();
        let block = fs.alloc_block().unwrap();
        assert_eq!(block, sb.data_firstblock);
        assert_eq!(fs.count_allocated(true).unwrap(), 1);
        fs.free_block(block).unwrap();
        assert_eq!(fs.free_block(block), Err(FsError::AlreadyFree));
        let disk = fs.into_device();
        let mut reopened = FileSystem::open(disk).unwrap();
        assert_eq!(reopened.count_allocated(true).unwrap(), 0);
    }

    #[test]
    fn file_system_rejects_a_bad_superblock() {
        let mut disk = SparseDisk::formatted(SuperBlock::default());
        let block = disk.blocks.get_mut(&0).unwrap();
        block[0] ^= 0xff;
        assert_eq!(
            FileSystem::open(disk).err(),
            Some(FsError::InvalidSuperBlock)
        );
    }

    #[test]
    fn block_access_goes_through_the_buffer_cache() {
        let sb = SuperBlock::default();
        let mut fs = FileSystem::open(SparseDisk::formatted(sb)).unwrap();
        let first = fs.get_block(sb.data_firstblock).unwrap();
        let second = fs.get_block(sb.data_firstblock).unwrap();
        assert_eq!(first, second);
        fs.block_data_mut(first).unwrap()[0] = 0x33;
        assert_eq!(fs.block_data(second).unwrap()[0], 0x33);
        fs.put_block(first).unwrap();
        fs.put_block(second).unwrap();
        // 打开文件系统时读过的第 0 块也还挂在 inactive 链上，所以至少能回收 1 页。
        assert!(fs.flush_buffers(N_BUFFER) >= 1);
        assert_eq!(fs.get_block(sb.total_blocks), Err(FsError::OutOfRange));
    }
}
