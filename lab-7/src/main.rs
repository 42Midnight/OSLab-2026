#![no_std]
#![no_main]

use core::{
    arch::asm,
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering},
};

mod arch;
#[macro_use]
mod console;
mod disk_syscall;
mod lab6_test;
mod mm;
mod mmap;
mod plic;
mod process;
mod process_table;
mod scheduler;
mod sleep_lock;
mod sync;
mod syscall;
mod task_context;
mod timer;
mod trap;
mod trap_user;
mod uart;
mod user_access;
mod user_image;
mod user_vm;
mod virtio;

core::arch::global_asm!(include_str!("entry.S"));
core::arch::global_asm!(include_str!("trap.S"));
core::arch::global_asm!(include_str!("trap_user.S"));
core::arch::global_asm!(include_str!("switch.S"));

extern "C" {
    /// 链接脚本导出的内核镜像末端物理地址（页对齐）。
    fn ekernel();
    /// 保存当前内核上下文并恢复下一个内核上下文。
    fn __switch(current: *mut task_context::TaskContext, next: *const task_context::TaskContext);
}

/// hart 0 发布 UART 初始化完成状态；其他 hart 以 Acquire 等待。
static STARTED: AtomicBool = AtomicBool::new(false);

/// hart 0 发布 trap/PLIC 全局初始化完成状态；hart 1 以 Acquire 等待。
static TRAPS_READY: AtomicBool = AtomicBool::new(false);

/// hart 0 发布 mmap 节点仓库初始化完成状态；hart 1 以 Acquire 等待。
static MMAP_READY: AtomicBool = AtomicBool::new(false);

/// hart 0 发布“根进程已可调度”状态；hart 1 以 Acquire 等待后进入自己的调度循环。
static ROOT_READY: AtomicBool = AtomicBool::new(false);

/// M-mode 委托掩码：把标准同步异常全部交给 S-mode。
const MEDELEG_ALL: usize = 0xffff;

/// M-mode 委托掩码：S-mode 软件中断（1）、时钟中断（5）、外部中断（9）。
///
/// 机器时钟中断 MTIP 不在此列，它由 M-mode 的 `timer_vector` 转成 SSIP。
const MIDELEG_S_MASK: usize = (1 << 1) | (1 << 5) | (1 << 9);

#[no_mangle]
extern "C" fn start(hart_id: usize) -> ! {
    let mut mstatus = arch::read_mstatus();
    mstatus &= !arch::MSTATUS_MPP_MASK;
    mstatus |= arch::MSTATUS_MPP_S;

    unsafe {
        arch::write_mstatus(mstatus);
        arch::write_mepc(rust_main as *const () as usize);
        arch::write_satp(0);
        arch::write_pmpaddr0(usize::MAX);
        arch::write_pmpcfg0(arch::PMP_R | arch::PMP_W | arch::PMP_X | arch::PMP_A_TOR);
        arch::write_tp(hart_id);

        // 委托：S-mode 的异常与软件/时钟/外部中断都从内核 trap 入口进入。
        // 用户态 trap 的入口由 trap_return 在进入 U-mode 前改成 trampoline。
        arch::write_medeleg(MEDELEG_ALL);
        arch::write_mideleg(MIDELEG_S_MASK);

        // 时钟在 M-mode 处理：预约第一次时钟事件并准备 timer_vector 的现场。
        timer::init_machine(hart_id);

        asm!("mret", options(noreturn));
    }
}

#[no_mangle]
extern "C" fn rust_main() -> ! {
    let hart_id = arch::hart_id();

    if hart_id == 0 {
        uart::init();
        STARTED.store(true, Ordering::Release);

        // 只有 hart 0 建立空闲页帧链表。
        unsafe {
            mm::frame_allocator_init(
                mm::PhysAddr(ekernel as *const () as usize),
                mm::PhysAddr(0x8800_0000),
            );
        }

        // 先运行内存自检；任一项失败都不得继续启用分页。
        let tests_ok = mm::run_tests();
        if !tests_ok {
            println!("lab-2 memory self-test failed; paging stays disabled");
            halt();
        }
    } else {
        // 先确认 UART 可用，保证后续任何输出都不会丢失。
        while !STARTED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }

    // 两个 hart 共用 hart 0 建立的同一张内核页表。
    let token = loop {
        let token = mm::kernel_token();
        if token != 0 {
            break token;
        }
        core::hint::spin_loop();
    };
    unsafe { arch::activate_page_table(token) };

    if hart_id == 0 {
        trap::init_global();
        TRAPS_READY.store(true, Ordering::Release);
    } else {
        while !TRAPS_READY.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
    trap::init_hart();
    if hart_id == 0 {
        uart::enable_receive_interrupt();
        mmap::init();
        MMAP_READY.store(true, Ordering::Release);
    } else {
        while !MMAP_READY.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }
    println!("hart {} traps enabled", hart_id);

    // 节点仓库自检必须由两个 hart 都参与，且都在进入调度器之前完成。
    if !mmap::pool_test(hart_id) {
        if hart_id == 0 {
            println!("lab-6 mmap-pool test: FAIL");
        }
        halt();
    }

    // 进程表必须先就位；自检自身以 barrier 起头，所以 hart 1 会在这里等 hart 0。
    if hart_id == 0 {
        process_table::init();
    }

    // 进程表自检：两个 hart 同时把 32 个槽位抢空，验证 PID 唯一与“表满拒绝”。
    if !lab6_test::process_table_test(hart_id) {
        halt();
    }
    // 调度器自检：两个 hart 同时在 8 个槽位上跑扫描 / 让出循环。
    if !lab6_test::scheduler_test(hart_id) {
        halt();
    }

    if hart_id == 0 {
        // Lab 7：先把 VirtIO 块设备、文件系统与磁盘中断跑通，
        // 这样根进程第一次执行磁盘系统调用时文件系统已经安装好。
        lab7_disk_test();
        // 自检用掉了不少 PID；根进程必须是 PID 1，所以先把分配器拨回去。
        if process_table::reset_pid().is_err() {
            println!("lab-6 process table: FAIL cannot reset the pid allocator");
            halt();
        }
        make_root_process(token);
        ROOT_READY.store(true, Ordering::Release);
    } else {
        while !ROOT_READY.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
    }

    // 根进程的 trampoline 映射是 hart 0 刚加进内核页表的，本 hart 的 TLB 里还没有，
    // 这里重新激活一次页表把 TLB 冲掉，否则首次 trap_return 会取指失败。
    unsafe { arch::activate_page_table(token) };

    // 两个 hart 各自进入调度循环，之后不再回到 rust_main。
    scheduler::scheduler()
}

/// Lab 7 的磁盘自检：驱动 → 超级块 → 位图 → 缓冲写回 → 中断计数 → 安装文件系统。
///
/// 必须在根进程可调度之前完成：`disk_syscall::install` 之后用户系统调用才看得到文件系统。
fn lab7_disk_test() {
    use lab7_disk::buffer::N_BUFFER;
    use lab7_disk::fs::FileSystem;

    let device = virtio::VirtioBlock::init().unwrap_or_else(|_| lab7_fail("virtio init"));
    let mut fs = FileSystem::open(device).unwrap_or_else(|_| lab7_fail("superblock"));
    let sb = fs.superblock();
    println!(
        "lab-7 layout: blocks={} inodes={} data_start={}",
        sb.total_blocks, sb.total_inodes, sb.data_firstblock
    );

    // 位图自检：分配后立即释放，磁盘上的位图应当回到全零。
    let inode = fs
        .alloc_inode()
        .unwrap_or_else(|_| lab7_fail("alloc inode"));
    let block = fs
        .alloc_block()
        .unwrap_or_else(|_| lab7_fail("alloc block"));
    fs.free_inode(inode)
        .unwrap_or_else(|_| lab7_fail("free inode"));
    fs.free_block(block)
        .unwrap_or_else(|_| lab7_fail("free block"));
    println!("lab-7 bitmap test: PASS");

    // 缓冲自检：写回后把页全部回收，再读同一块必须从磁盘重新装载。
    let block = sb.data_firstblock + 500;
    let handle = fs
        .get_block(block)
        .unwrap_or_else(|_| lab7_fail("get block"));
    fs.block_data_mut(handle)
        .unwrap_or_else(|_| lab7_fail("block data"))[0] = 0x7a;
    fs.write_block(handle)
        .unwrap_or_else(|_| lab7_fail("write block"));
    fs.put_block(handle)
        .unwrap_or_else(|_| lab7_fail("put block"));
    fs.flush_buffers(N_BUFFER);
    let handle = fs
        .get_block(block)
        .unwrap_or_else(|_| lab7_fail("reload block"));
    if fs
        .block_data(handle)
        .unwrap_or_else(|_| lab7_fail("reload data"))[0]
        != 0x7a
    {
        lab7_fail("buffer read-write");
    }
    fs.put_block(handle)
        .unwrap_or_else(|_| lab7_fail("put reloaded block"));
    println!("lab-7 buffer read-write test: PASS");

    // 磁盘中断必须真的到达过，否则说明 PLIC 的 IRQ 1 没接上。
    if virtio::irq_count() == 0 {
        lab7_fail("virtio irq");
    }
    println!("lab-7 virtio irq test: PASS count={}", virtio::irq_count());
    disk_syscall::install(fs);
}

/// 磁盘自检失败：打印阶段名后停机，避免半初始化的文件系统被用户态看到。
fn lab7_fail(step: &str) -> ! {
    println!("lab-7 {}: FAIL", step);
    halt()
}

/// 建立根进程：占住槽位 0、装载 ELF、初始化现场，然后发布为可调度。
fn make_root_process(kernel_satp: usize) {
    // 内核地址空间全局共享，fork 出来的子进程也要用同一个 satp 回到内核。
    process::set_kernel_satp(kernel_satp);
    trap_user::init();

    let slot = match process_table::alloc() {
        Ok(slot) => slot,
        Err(error) => {
            println!("lab-6 root: {}", error);
            halt();
        }
    };
    if slot != process_table::ROOT_SLOT {
        println!("lab-6 root: expected slot 0, got {}", slot);
        halt();
    }

    let pid = process_table::pid_of(slot);
    let mut root = match process::UserProcess::from_elf(user_image::USER_ELF, pid) {
        Ok(root) => root,
        Err(error) => {
            println!("lab-6 elf load failed: {}", error);
            halt();
        }
    };
    println!(
        "lab-6 root process: pid={} entry={:#x} segments={} heap_base={:#x} heap_top={:#x} user_sp={:#x} stack_pages={} pages={}",
        root.pid(),
        root.entry(),
        root.segment_count(),
        root.heap_base(),
        root.heap_top(),
        root.user_sp(),
        root.stack_pages(),
        root.loaded_pages()
    );

    if !root.layout_check() {
        println!("lab-6 address-space test: FAIL");
        halt();
    }
    // 每个槽位有自己的 128 KiB 内核栈，根进程用的是槽位 0 的那一块。
    root.init_trap_context(kernel_satp, process_table::kernel_stack_top(slot));
    if let Err(error) = process_table::install(slot, root) {
        println!("lab-6 root: {}", error);
        halt();
    }
    if let Err(error) = process_table::publish(slot, None) {
        println!("lab-6 root: {}", error);
        halt();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    // 走不加锁的直写：panic 可能正是发生在持有打印锁的临界区里，
    // 此时任何 println! 都会在同一把锁上自旋死锁，把线索一起锁死。
    console::raw_write(b"\n[panic] hart ");
    let hart = arch::hart_id();
    console::raw_write(if hart == 0 { b"0" } else { b"1" });
    console::raw_write(b": ");
    let mut buffer = [0u8; 256];
    if let Some(message) = info.message().as_str() {
        let bytes = message.as_bytes();
        let length = bytes.len().min(buffer.len());
        buffer[..length].copy_from_slice(&bytes[..length]);
        console::raw_write(&buffer[..length]);
    }
    console::raw_write(b"\n");
    halt()
}

fn halt() -> ! {
    arch::disable_interrupts();
    loop {
        arch::wait_for_interrupt();
    }
}
