//! Lab 6 的内核侧自检与验收输出。
//!
//! 这里集中存放“证明某条约束真的成立”的统计量，避免把测试代码散进调度和进程表。
//! 自动验收脚本只关心最终的 PASS 行，但这些行必须由真实观察到的事实驱动。

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::{
    process_table::{self, ProcessState, NPROC},
    scheduler::NCPU,
};

const NO_OWNER: usize = usize::MAX;

/// 跨 hart 会合点。mmap 自检已经用掉 0..2，这里从 3 开始。
static BARRIERS: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

/// 两个 hart 在此会合；必须等满 [`NCPU`] 个参与者才能继续。
pub fn barrier(index: usize) {
    BARRIERS[index].fetch_add(1, Ordering::AcqRel);
    while BARRIERS[index].load(Ordering::Acquire) < NCPU {
        core::hint::spin_loop();
    }
}

/// 可重复使用的会合点：调度器自检要在“轮次”之间反复同步两个 hart。
///
/// 入参 `expected` 固定为 [`NCPU`]，用“代”计数避免一次性栅栏不能复用的问题。
static ROUND_COUNT: AtomicUsize = AtomicUsize::new(0);
static ROUND_GEN: AtomicUsize = AtomicUsize::new(0);

pub fn round_barrier() {
    let generation = ROUND_GEN.load(Ordering::Acquire);
    if ROUND_COUNT.fetch_add(1, Ordering::AcqRel) + 1 == NCPU {
        ROUND_COUNT.store(0, Ordering::Release);
        ROUND_GEN.store(generation + 1, Ordering::Release);
    } else {
        while ROUND_GEN.load(Ordering::Acquire) == generation {
            core::hint::spin_loop();
        }
    }
}

// ---------------------------------------------------------------- 进程表自检

static CLAIM_OWNER: [AtomicUsize; NPROC] = [const { AtomicUsize::new(NO_OWNER) }; NPROC];
static TABLE_CLAIMS: AtomicUsize = AtomicUsize::new(0);
static TABLE_DUPLICATE: AtomicBool = AtomicBool::new(false);
static TABLE_VERDICT: AtomicBool = AtomicBool::new(false);

/// 两个 hart 同时抢槽位，直到表满。
///
/// 验证四件事：32 个槽位各被发出一次、PID 非零且互不相同、表满后再分配必须失败、
/// 全部回收后槽位可以重新分配。
pub fn process_table_test(hart_id: usize) -> bool {
    for owner in CLAIM_OWNER.iter() {
        owner.store(NO_OWNER, Ordering::Relaxed);
    }
    TABLE_CLAIMS.store(0, Ordering::Relaxed);
    TABLE_DUPLICATE.store(false, Ordering::Relaxed);
    TABLE_VERDICT.store(false, Ordering::Relaxed);
    barrier(3);

    loop {
        match process_table::alloc() {
            Ok(slot) => {
                if CLAIM_OWNER[slot]
                    .compare_exchange(NO_OWNER, hart_id, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    TABLE_DUPLICATE.store(true, Ordering::Release);
                }
                TABLE_CLAIMS.fetch_add(1, Ordering::AcqRel);
            }
            Err(_) => break,
        }
    }
    barrier(4);

    if hart_id == 0 {
        let mut ok = TABLE_CLAIMS.load(Ordering::Acquire) == NPROC
            && !TABLE_DUPLICATE.load(Ordering::Acquire);
        let mut pids = [0usize; NPROC];
        for slot in 0..NPROC {
            if CLAIM_OWNER[slot].load(Ordering::Acquire) == NO_OWNER {
                ok = false;
            }
            let (state, pid) = process_table::snapshot(slot);
            if state != ProcessState::Embryo || pid == 0 {
                ok = false;
            }
            pids[slot] = pid;
        }
        for i in 0..NPROC {
            for j in (i + 1)..NPROC {
                if pids[i] == pids[j] {
                    ok = false;
                }
            }
        }
        // 表已经满了，再申请一次必须被拒绝。
        if process_table::alloc().is_ok() {
            ok = false;
        }
        TABLE_VERDICT.store(ok, Ordering::Release);
    }
    barrier(5);

    let mut ok = TABLE_VERDICT.load(Ordering::Acquire);
    for slot in 0..NPROC {
        if CLAIM_OWNER[slot].load(Ordering::Acquire) == hart_id
            && process_table::discard_test_slot(slot).is_err()
        {
            ok = false;
        }
    }
    barrier(6);

    if hart_id == 0 {
        // 槽位全部回到 Unused 之后必须立即可用。
        match process_table::alloc() {
            Ok(slot) => {
                if process_table::discard_test_slot(slot).is_err() {
                    ok = false;
                }
            }
            Err(_) => ok = false,
        }
        TABLE_VERDICT.store(ok, Ordering::Release);
    }
    barrier(7);

    let ok = TABLE_VERDICT.load(Ordering::Acquire);
    if hart_id == 0 {
        println!(
            "lab-6 process-table test: {}",
            if ok { "PASS" } else { "FAIL" }
        );
    }
    ok
}

// ---------------------------------------------------------------- 调度器自检

const SCHED_SLOTS: usize = 8;
const SCHED_ROUNDS: usize = 16;

static SCHED_PICKS: [AtomicUsize; NPROC] = [const { AtomicUsize::new(0) }; NPROC];
static SCHED_PICKS_BY_HART: [AtomicUsize; NCPU] = [const { AtomicUsize::new(0) }; NCPU];
static SCHED_ROUND_PICK: [AtomicUsize; NCPU] = [const { AtomicUsize::new(NO_OWNER) }; NCPU];
static SCHED_VERDICT: AtomicBool = AtomicBool::new(true);

/// 两个 hart 一起在 8 个可调度槽位上跑扫描 / 让出循环。
///
/// 验证：同一槽位不会被两个 hart 同时选中、每次让出后状态回到 `Runnable`、
/// 两个 hart 都实际选中过进程。
pub fn scheduler_test(hart_id: usize) -> bool {
    if hart_id == 0 {
        for counter in SCHED_PICKS.iter() {
            counter.store(0, Ordering::Relaxed);
        }
        for counter in SCHED_PICKS_BY_HART.iter() {
            counter.store(0, Ordering::Relaxed);
        }
        SCHED_VERDICT.store(true, Ordering::Relaxed);
    }
    for pick in SCHED_ROUND_PICK.iter() {
        pick.store(usize::MAX, Ordering::Relaxed);
    }
    barrier(0);

    // 两个 hart 各自把一批槽位从 Embryo 发布成 Runnable。
    let mut owned = [usize::MAX; SCHED_SLOTS];
    let mut prepared = true;
    for index in 0..SCHED_SLOTS {
        match process_table::alloc() {
            Ok(slot) => owned[index] = slot,
            Err(_) => {
                prepared = false;
                break;
            }
        }
        if process_table::publish(owned[index], None).is_err() {
            prepared = false;
        }
    }
    if !prepared {
        SCHED_VERDICT.store(false, Ordering::Release);
    }
    barrier(1);

    let mut picks = 0usize;
    if prepared {
        for _ in 0..SCHED_ROUNDS {
            // 同一轮里两个 hart 同时挑：被挑中的槽位立刻变成 Running，对方就挑不到它。
            let picked = match process_table::pick_next(hart_id) {
                Some(slot) => {
                    picks += 1;
                    SCHED_PICKS_BY_HART[hart_id].fetch_add(1, Ordering::AcqRel);
                    Some(slot)
                }
                None => None,
            };
            SCHED_ROUND_PICK[hart_id].store(picked.unwrap_or(usize::MAX), Ordering::Release);
            round_barrier();

            // 排他性：两个 hart 在本轮必须挑到不同槽位，且都不为空。
            let mine = SCHED_ROUND_PICK[hart_id].load(Ordering::Acquire);
            let other = SCHED_ROUND_PICK[(hart_id + 1) % NCPU].load(Ordering::Acquire);
            if mine == usize::MAX || other == usize::MAX || mine == other {
                SCHED_VERDICT.store(false, Ordering::Release);
            }
            round_barrier();

            // 模拟“进程主动让出”：Running → SwitchingRunnable → Runnable。
            if let Some(slot) = picked {
                SCHED_PICKS[slot].fetch_add(1, Ordering::AcqRel);
                if !process_table::mark_switching_runnable(slot) {
                    SCHED_VERDICT.store(false, Ordering::Release);
                    break;
                }
                process_table::finish_switch(slot);
            }
            round_barrier();
        }
    }
    SCHED_PICKS_BY_HART[hart_id].store(picks, Ordering::Release);
    barrier(2);

    if hart_id == 0 {
        let mut verdict = SCHED_VERDICT.load(Ordering::Acquire);
        for hart in 0..NCPU {
            if SCHED_PICKS_BY_HART[hart].load(Ordering::Acquire) == 0 {
                verdict = false;
            }
        }
        // 每个被发布过的槽位都必须被扫到，而且至少有一个槽位被扫到两次：
        // 后者正是“让出之后还能被再次选中”的证据。
        let mut revisited = false;
        for counter in SCHED_PICKS.iter() {
            let times = counter.load(Ordering::Acquire);
            if times >= 2 {
                revisited = true;
            }
        }
        if !revisited {
            verdict = false;
        }
        for index in 0..owned.len() {
            let slot = owned[index];
            if slot == usize::MAX {
                verdict = false;
                break;
            }
            if SCHED_PICKS[slot].load(Ordering::Acquire) == 0 {
                verdict = false;
            }
            if process_table::snapshot(slot).0 != ProcessState::Runnable {
                verdict = false;
            }
        }
        SCHED_VERDICT.store(verdict, Ordering::Release);
    }
    barrier(3);

    for index in 0..SCHED_SLOTS {
        if owned[index] != usize::MAX {
            let _ = process_table::discard_test_slot(owned[index]);
        }
    }
    round_barrier();

    let verdict = SCHED_VERDICT.load(Ordering::Acquire);
    if hart_id == 0 {
        println!(
            "lab-6 scheduler test: {}",
            if verdict { "PASS" } else { "FAIL" }
        );
    }
    verdict
}

// ---------------------------------------------------------------- 用户态抢占

static PREEMPT_SLOT: [AtomicUsize; NPROC] = [const { AtomicUsize::new(0) }; NPROC];
static PREEMPT_HART: [AtomicUsize; NCPU] = [const { AtomicUsize::new(0) }; NCPU];
static PREEMPT_REPORTED: AtomicBool = AtomicBool::new(false);

/// 用户态时钟中断就在抢占点：记录是哪个槽位、哪个 hart 被时钟打断。
///
/// 判定条件：至少有两条用户执行流各被抢占两次以上，且两个 hart 都参与过，
/// 说明抢占不是只有一个 hart 在“自娱自乐”。
pub fn note_user_preemption(slot: usize, hart: usize) {
    if slot >= NPROC || hart >= NCPU || PREEMPT_REPORTED.load(Ordering::Acquire) {
        return;
    }
    PREEMPT_SLOT[slot].fetch_add(1, Ordering::AcqRel);
    PREEMPT_HART[hart].fetch_add(1, Ordering::AcqRel);
    if PREEMPT_HART[0].load(Ordering::Acquire) == 0 || PREEMPT_HART[1].load(Ordering::Acquire) == 0
    {
        return;
    }
    let mut ready = 0usize;
    for slot in 0..NPROC {
        if PREEMPT_SLOT[slot].load(Ordering::Acquire) >= 2 {
            ready += 1;
        }
    }
    if ready >= 2 && !PREEMPT_REPORTED.swap(true, Ordering::AcqRel) {
        println!("lab-6 preemption test: PASS");
    }
}

// ---------------------------------------------------------------- fork / wait

static FORK_REPORTED: AtomicBool = AtomicBool::new(false);

/// fork 成功（克隆已完成隔离检查、槽位已发布）之后报告一次。
pub fn note_fork(parent_slot: usize, child_slot: usize) {
    if FORK_REPORTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let parent_pid = process_table::pid_of(parent_slot);
    let child_pid = process_table::pid_of(child_slot);
    let parent_root = process_table::process_mut(parent_slot).map(|p| p.root_ppn());
    let child_root = process_table::process_mut(child_slot).map(|p| p.root_ppn());
    let same_root = match (parent_root, child_root) {
        (Some(parent), Some(child)) => parent == child,
        _ => true,
    };
    println!(
        "lab-6 fork test: {} parent_pid={} child_pid={} roots={:?}/{:?}",
        if same_root { "FAIL" } else { "PASS" },
        parent_pid,
        child_pid,
        parent_root,
        child_root
    );
}

static WAIT_REPORTED: AtomicBool = AtomicBool::new(false);

/// 子进程退出码已成功写回用户地址、槽位也已回收之后报告一次。
pub fn note_wait(pid: usize, code: i32) {
    if WAIT_REPORTED.swap(true, Ordering::AcqRel) {
        return;
    }
    println!(
        "lab-6 wait-exit test: {} pid={} exit_code={}",
        if code != 0 { "PASS" } else { "FAIL" },
        pid,
        code
    );
}

// ---------------------------------------------------------------- 睡眠唤醒

static WAKEUPS: AtomicUsize = AtomicUsize::new(0);
static TIMED_SLEEPS: AtomicUsize = AtomicUsize::new(0);
static SLEEP_REPORTED: AtomicBool = AtomicBool::new(false);

/// 一次定时睡眠按时返回：`elapsed >= requested` 才计数。
pub fn note_timed_sleep(elapsed: usize, requested: usize) {
    if requested > 0 && elapsed >= requested {
        TIMED_SLEEPS.fetch_add(1, Ordering::AcqRel);
    }
    report_sleep();
}

/// `wakeup` 把 `count` 个睡眠者重新放回可调度状态。
pub fn note_wakeup(count: usize) {
    WAKEUPS.fetch_add(count, Ordering::AcqRel);
    report_sleep();
}

fn report_sleep() {
    if SLEEP_REPORTED.load(Ordering::Acquire) {
        return;
    }
    if TIMED_SLEEPS.load(Ordering::Acquire) < 2 || WAKEUPS.load(Ordering::Acquire) < 2 {
        return;
    }
    if !SLEEP_REPORTED.swap(true, Ordering::AcqRel) {
        println!("lab-6 sleep-wakeup test: PASS");
    }
}

// ---------------------------------------------------------------- 睡眠锁

static SLEEPLOCK_REPORTED: AtomicBool = AtomicBool::new(false);

/// 睡眠锁自检的一次完整临界区：`max_inside` 必须始终是 1。
pub fn note_sleeplock(max_inside: usize, entered: usize, waited: usize) {
    if SLEEPLOCK_REPORTED.load(Ordering::Acquire) {
        return;
    }
    if max_inside != 1 || entered < 8 || waited == 0 {
        return;
    }
    if !SLEEPLOCK_REPORTED.swap(true, Ordering::AcqRel) {
        println!(
            "lab-6 sleeplock test: PASS entered={} max_inside={} slept_waiters={}",
            entered, max_inside, waited
        );
    }
}
