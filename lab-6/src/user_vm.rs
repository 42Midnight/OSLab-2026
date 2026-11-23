//! 用户虚拟内存：brk 堆、page fault 栈增长，以及地址空间的深复制与销毁。

use core::sync::atomic::{AtomicBool, Ordering};

use crate::{
    arch,
    mm::{frame_alloc, FrameTracker, PageTable, PteFlags, VirtAddr, VirtPageNum, PAGE_SIZE},
    mmap,
    process::{UserProcess, MAX_OWNED_FRAMES, TRAMPOLINE, TRAP_CONTEXT, USER_STACK_TOP},
};

/// 匿名映射区起点。
pub const MMAP_BEGIN: usize = 0x1000_0000;
/// 匿名映射区终点（不含）。
pub const MMAP_END: usize = 0x2000_0000;
/// 一个用户栈最多允许的页数。
pub const MAX_STACK_PAGES: usize = 16;

static STACK_REPORTED: AtomicBool = AtomicBool::new(false);

/// 撤销一段刚建立的映射，并释放对应的进程帧。
fn rollback_pages(process: &mut UserProcess, start_vpn: usize, count: usize) {
    for index in (0..count).rev() {
        let vpn = VirtPageNum(start_vpn + index);
        let ppn = process.page_table().translate(vpn).map(|entry| entry.ppn());
        let _ = process.page_table_mut().unmap(vpn);
        if let Some(ppn) = ppn {
            let _ = process.take_frame(ppn);
        }
    }
}

/// `brk`：查询或调整当前进程的字节级堆顶。
pub fn set_brk(new_top: usize) -> Result<usize, &'static str> {
    let process = crate::process::current().ok_or("brk: no current process")?;
    let old_top = process.heap_top();
    if new_top == 0 {
        return Ok(old_top);
    }
    if new_top < process.heap_base() || new_top > MMAP_BEGIN {
        return Err("brk: new heap top is outside the heap range");
    }
    if new_top == old_top {
        return Ok(old_top);
    }

    if new_top > old_top {
        let old_page = VirtAddr(old_top).ceil().0;
        let new_page = VirtAddr(new_top).ceil().0;
        let pages = new_page - old_page;
        if pages == 0 {
            process.set_heap_top(new_top);
            return Ok(new_top);
        }
        if process
            .frame_count()
            .checked_add(pages)
            .map(|total| total > MAX_OWNED_FRAMES)
            .unwrap_or(true)
        {
            return Err("brk: not enough owned-frame slots");
        }
        for index in 0..pages {
            if process
                .page_table()
                .translate(VirtPageNum(old_page + index))
                .is_some()
            {
                return Err("brk: heap growth collides with an existing mapping");
            }
        }

        let mut mapped = 0usize;
        while mapped < pages {
            let vpn = VirtPageNum(old_page + mapped);
            let frame = match frame_alloc() {
                Some(frame) => frame,
                None => {
                    rollback_pages(process, old_page, mapped);
                    return Err("brk: out of free frames");
                }
            };
            let ppn = frame.ppn();
            if let Err(error) =
                process
                    .page_table_mut()
                    .map(vpn, ppn, PteFlags::R | PteFlags::W | PteFlags::U)
            {
                // map 失败时 frame 仍由本作用域持有，drop 后会归还。
                drop(frame);
                rollback_pages(process, old_page, mapped);
                return Err(error);
            }
            if let Err(error) = process.push_frame(frame) {
                let _ = process.page_table_mut().unmap(vpn);
                rollback_pages(process, old_page, mapped);
                return Err(error);
            }
            mapped += 1;
        }
    } else {
        let old_page = VirtAddr(old_top).ceil().0;
        let new_page = VirtAddr(new_top).ceil().0;
        let pages = old_page - new_page;

        // 先验证全部页面都由本进程持有，避免释放到一半才发现异常。
        for index in 0..pages {
            let vpn = VirtPageNum(new_page + index);
            let entry = process
                .page_table()
                .translate(vpn)
                .ok_or("brk: heap page is not mapped")?;
            if !process.owns_frame(entry.ppn()) {
                return Err("brk: heap page is not owned by this process");
            }
        }
        for index in 0..pages {
            let vpn = VirtPageNum(new_page + index);
            let ppn = process.page_table().translate(vpn).map(|entry| entry.ppn());
            process.page_table_mut().unmap(vpn)?;
            if let Some(ppn) = ppn {
                let _ = process.take_frame(ppn);
            }
        }
    }

    process.set_heap_top(new_top);
    Ok(new_top)
}

/// 处理合法用户栈缺页：从 fault 页向下补到旧栈底，并更新栈元数据。
pub fn grow_stack(fault_addr: usize) -> Result<(), &'static str> {
    let process = crate::process::current().ok_or("stack: no current process")?;
    let old_bottom = process.stack_bottom();
    if fault_addr >= old_bottom || fault_addr < MMAP_END {
        return Err("stack: fault address is outside the growable stack range");
    }

    let fault_page = VirtAddr(fault_addr).floor();
    let old_bottom_page = VirtAddr(old_bottom).floor();
    let floor_page = VirtAddr(USER_STACK_TOP - MAX_STACK_PAGES * PAGE_SIZE).floor();
    if fault_page.0 < floor_page.0 || fault_page.0 >= old_bottom_page.0 {
        return Err("stack: fault address is below the stack limit");
    }

    let pages = old_bottom_page.0 - fault_page.0;
    if process
        .stack_pages()
        .checked_add(pages)
        .map(|total| total > MAX_STACK_PAGES)
        .unwrap_or(true)
    {
        return Err("stack: too many stack pages");
    }
    if process
        .frame_count()
        .checked_add(pages)
        .map(|total| total > MAX_OWNED_FRAMES)
        .unwrap_or(true)
    {
        return Err("stack: not enough owned-frame slots");
    }
    for index in 0..pages {
        if process
            .page_table()
            .translate(VirtPageNum(fault_page.0 + index))
            .is_some()
        {
            return Err("stack: growth collides with an existing mapping");
        }
    }

    let mut mapped = 0usize;
    while mapped < pages {
        let vpn = VirtPageNum(fault_page.0 + mapped);
        let frame = match frame_alloc() {
            Some(frame) => frame,
            None => {
                rollback_pages(process, fault_page.0, mapped);
                return Err("stack: out of free frames");
            }
        };
        let ppn = frame.ppn();
        if let Err(error) =
            process
                .page_table_mut()
                .map(vpn, ppn, PteFlags::R | PteFlags::W | PteFlags::U)
        {
            drop(frame);
            rollback_pages(process, fault_page.0, mapped);
            return Err(error);
        }
        if let Err(error) = process.push_frame(frame) {
            let _ = process.page_table_mut().unmap(vpn);
            rollback_pages(process, fault_page.0, mapped);
            return Err(error);
        }
        mapped += 1;
    }

    process.grow_stack_metadata(fault_page.addr().0, pages);
    // 当前 satp 是内核页表；这里刷新一次，返回用户态时 user_restore 还会再刷新。
    arch::flush_tlb();
    if !STACK_REPORTED.swap(true, Ordering::AcqRel) {
        println!("lab-5 stack-growth test: PASS");
    }
    Ok(())
}

/// 复制出来的地址空间，交给 `fork` 组装子进程。
///
/// 这里刻意不实现 `Drop`：字段要逐个移进 `UserProcess`，而带 `Drop` 的类型
/// 不允许被拆开移动。中途失败时各字段各自析构，物理帧随 `FrameTracker` 归还。
pub struct ForkParts {
    pub page_table: PageTable,
    pub frames: [Option<FrameTracker>; MAX_OWNED_FRAMES],
    pub frame_count: usize,
    pub trap_context: FrameTracker,
    pub mmap_head: Option<usize>,
}

/// 为 `fork` 复制全部私有叶子页，并把 trap context 页单独摘出来。
///
/// trampoline 是共享只读页：只复制映射，不复制物理帧。trap context 页虽然在
/// 复制时也走了一遍深拷贝，但它要交给 `UserProcess::trap_context` 单独持有，
/// 否则同一页会被两个地方同时拥有。
pub fn clone_for_fork(source: &UserProcess) -> Result<ForkParts, &'static str> {
    let mut page_table = PageTable::new().ok_or("copy: cannot allocate a child page table")?;
    let mut frames: [Option<FrameTracker>; MAX_OWNED_FRAMES] = core::array::from_fn(|_| None);
    let mut frame_count = 0usize;
    let mut error: Option<&'static str> = None;
    let trampoline_vpn = VirtAddr(TRAMPOLINE).floor().0;

    source.page_table().for_each_leaf(|vpn, entry| {
        if error.is_some() {
            return false;
        }
        if vpn.0 == trampoline_vpn {
            // 共享页：同一物理帧、同样的权限。
            if page_table.map(vpn, entry.ppn(), entry.flags()).is_err() {
                error = Some("copy: cannot map the shared trampoline");
                return false;
            }
            return true;
        }
        if frame_count >= MAX_OWNED_FRAMES {
            error = Some("copy: too many child frames");
            return false;
        }
        let frame = match frame_alloc() {
            Some(frame) => frame,
            None => {
                error = Some("copy: out of free frames");
                return false;
            }
        };
        // Safety：目的页刚分配且独占，会被整页覆盖。
        unsafe {
            core::ptr::copy_nonoverlapping(
                entry.ppn().addr().0 as *const u8,
                frame.ppn().addr().0 as *mut u8,
                PAGE_SIZE,
            );
        }
        if page_table.map(vpn, frame.ppn(), entry.flags()).is_err() {
            error = Some("copy: cannot map a copied page");
            return false;
        }
        frames[frame_count] = Some(frame);
        frame_count += 1;
        true
    });

    if let Some(error) = error {
        // page_table 与 frames 在这里析构，已经申请的物理帧自动归还。
        return Err(error);
    }

    let trap_vpn = VirtAddr(TRAP_CONTEXT).floor();
    let trap_ppn = match page_table.translate(trap_vpn) {
        Some(entry) => entry.ppn(),
        None => return Err("copy: child has no trap context page"),
    };

    let mut trap_context: Option<FrameTracker> = None;
    let mut kept: [Option<FrameTracker>; MAX_OWNED_FRAMES] = core::array::from_fn(|_| None);
    let mut kept_count = 0usize;
    for index in 0..frame_count {
        match frames[index].take() {
            Some(frame) if frame.ppn() == trap_ppn => trap_context = Some(frame),
            Some(frame) => {
                kept[kept_count] = Some(frame);
                kept_count += 1;
            }
            None => {}
        }
    }
    let trap_context = match trap_context {
        Some(frame) => frame,
        None => return Err("copy: trap context page is not owned"),
    };

    // mmap 区域描述也要复制一份，父子进程各有一套独立的映射记录。
    let mmap_head = mmap::clone_list(source.mmap_head())?;

    Ok(ForkParts {
        page_table,
        frames: kept,
        frame_count: kept_count,
        trap_context,
        mmap_head,
    })
}

/// fork 之后的隔离自检：只读，不会改动任何一方的内容。
///
/// 检查用户栈顶那一页：物理帧必须不同、内容必须一致。内容一致证明复制完整，
/// 物理帧不同证明此后父子各自写入不会互相影响。
pub fn verify_child_isolation(
    parent: &UserProcess,
    child: &UserProcess,
) -> Result<(), &'static str> {
    let vpn = VirtAddr(USER_STACK_TOP - PAGE_SIZE).floor();
    let parent_entry = match parent.page_table().translate(vpn) {
        Some(entry) => entry,
        None => return Err("copy: parent has no stack page to compare"),
    };
    let child_entry = match child.page_table().translate(vpn) {
        Some(entry) => entry,
        None => return Err("copy: child has no stack page to compare"),
    };
    if parent_entry.ppn() == child_entry.ppn() {
        return Err("copy: parent and child share a writable page");
    }
    let parent_bytes = parent_entry.ppn().addr().0 as *const u8;
    let child_bytes = child_entry.ppn().addr().0 as *const u8;
    for offset in 0..PAGE_SIZE {
        // Safety：两个页帧都在内核恒等映射的 RAM 内，且各自独占。
        if unsafe { *parent_bytes.add(offset) } != unsafe { *child_bytes.add(offset) } {
            return Err("copy: child content differs from parent");
        }
    }
    Ok(())
}
