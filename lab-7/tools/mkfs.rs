use std::env;
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

#[allow(dead_code)]
#[path = "../src/layout.rs"]
mod layout;

use layout::{SuperBlock, BLOCK_SIZE, DEFAULT_DATA_BLOCKS, DEFAULT_INODES};

fn main() {
    let output = env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("disk.img"));
    let sb = SuperBlock::new(DEFAULT_INODES, DEFAULT_DATA_BLOCKS);
    assert!(sb.validate());

    let mut disk = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&output)
        .unwrap_or_else(|error| panic!("cannot create {}: {error}", output.display()));
    disk.set_len(u64::from(sb.total_blocks) * BLOCK_SIZE as u64)
        .expect("cannot size disk image");

    let mut first = [0_u8; BLOCK_SIZE];
    sb.encode(&mut first);
    disk.seek(SeekFrom::Start(0)).expect("cannot seek disk image");
    disk.write_all(&first).expect("cannot write superblock");
    disk.sync_all().expect("cannot sync disk image");

    println!(
        "mkfs: {} blocks, {} bytes/block, {} inodes -> {}",
        sb.total_blocks,
        sb.block_size,
        sb.total_inodes,
        output.display()
    );
}
