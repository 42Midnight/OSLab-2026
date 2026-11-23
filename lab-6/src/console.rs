//! 基于 `core::fmt` 的格式化输出，串口写入由全局自旋锁保护。

use core::fmt::{self, Write};

use crate::{sync::SpinLock, uart};

struct Console;

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for byte in text.bytes() {
            uart::putchar(byte);
        }
        Ok(())
    }
}

/// 保护一次完整格式化输出的全局锁。
///
/// 锁必须覆盖整个 `write_fmt`，只对单字符加锁仍会让两条消息在字符之间交错。
///
/// 中断处理里的回显也必须走这把锁：否则回显字符会插进另一个 hart 正在打印的
/// 消息中间（例如把 `hart 1 traps enabled` 变成 `hart K1 traps enabled`）。
/// `SpinLock` 在加锁前关闭本 hart 的 S-mode 中断，所以中断处理持锁不会自死锁。
static PRINT_LOCK: SpinLock = SpinLock::new();

/// 有界自旋的次数：正常一次输出只要几微秒，等这么久还拿不到锁说明持有者已经出事。
const LOCK_SPIN_LIMIT: usize = 2_000_000;

/// 不加锁地写一段字节。
///
/// 只给“持锁者可能已经不在”的兜底路径用：panic、异常处理、串口锁超时。
/// 它有可能会和别的 hart 的字符交错，但绝不会再阻塞。
pub fn raw_write(text: &[u8]) {
    for byte in text {
        uart::putchar(*byte);
    }
}

/// 不加锁、不走 `core::fmt` 的十六进制直写：trap / panic 现场专用。
///
/// 这类现场可能正持有 `PRINT_LOCK`（例如在 `println!` 内部出异常），
/// 任何取锁的打印都会自己锁死自己，所以只允许纯 `putchar` 直写。
pub fn raw_write_hex(label: &[u8], value: usize) {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    raw_write(label);
    let mut buffer = [0u8; 18];
    buffer[0] = b'0';
    buffer[1] = b'x';
    for index in 0..16 {
        let shift = (15 - index) * 4;
        buffer[2 + index] = HEX[(value >> shift) & 0xf];
    }
    raw_write(&buffer);
    raw_write(b"\n");
}

pub fn print(arguments: fmt::Arguments<'_>) {
    for _ in 0..LOCK_SPIN_LIMIT {
        if let Some(_guard) = PRINT_LOCK.try_lock() {
            Console.write_fmt(arguments).ok();
            return;
        }
        core::hint::spin_loop();
    }

    // 有界自旋失败了：持锁的 hart 大概已经死在临界区里。
    // 这里退化成不加锁输出，保证信息能出来，也不会把本 hart 一起搭进去。
    raw_write(b"\n[console] print lock timeout, output without lock\n");
    let mut console = Console;
    console.write_fmt(arguments).ok();
}

/// 在串口锁的保护下执行 `body`，用于把中断里的多次回显合并成一段不被打断的输出。
///
/// 临界区内**不能**再调用 `println!`：这把锁不可重入，重入会在同一个 hart 上自旋死锁。
pub fn with_lock<T>(body: impl FnOnce() -> T) -> T {
    let _guard = PRINT_LOCK.lock();
    body()
}

/// 不换行的格式化输出，供 `SYS_PRINT_STR` / `SYS_PRINT_INT` 拼接一行内容。
macro_rules! print {
    ($format:expr $(, $argument:expr)* $(,)?) => {
        $crate::console::print(format_args!($format $(, $argument)*))
    };
}

macro_rules! println {
    () => {
        $crate::console::print(format_args!("\n"))
    };
    ($format:expr $(, $argument:expr)* $(,)?) => {
        $crate::console::print(format_args!(concat!($format, "\n") $(, $argument)*))
    };
}
