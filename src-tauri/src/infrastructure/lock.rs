//! 请求路径上的互斥锁获取：容忍中毒。
//!
//! `Mutex` 在某持有线程 panic 后进入中毒态，此后所有 `lock().unwrap()` 都会跟着
//! panic——一个后台任务的 panic 会把后续每一个正常请求（mock 注册、诊断查询、
//! 代理观测）再 panic 掉。中毒只说明「某次临界区没走完」；登记表、环形缓冲这类
//! 结构的锁不变量并不依赖临界区走完（最坏是丢一次中间态），取回内部数据继续用
//! 比级联 panic 可取。
//!
//! 只用于**短临界区**且数据可在 panic 后安全复用的锁；不改变锁的持有时长，
//! 也不该套在「临界区中途退出会破坏不变量」的结构上。

use std::sync::{Mutex, MutexGuard, PoisonError};

/// 取锁；已中毒则取回内部数据继续用（`PoisonError::into_inner`）。
pub fn lock_or_poison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 中毒后仍能取到数据：另一线程持锁 panic → 本线程拿到的是原数据而非 panic
    #[test]
    fn poisoned_mutex_still_yields_inner_data() {
        let m = Mutex::new(vec![1, 2, 3]);
        let arc = std::sync::Arc::new(m);
        let writer = std::sync::Arc::clone(&arc);
        let _ = std::thread::spawn(move || {
            let mut guard = writer.lock().unwrap();
            guard.push(4);
            panic!("持锁线程崩溃，制造中毒");
        })
        .join();
        assert!(arc.lock().is_err_and(|e| e.into_inner().len() == 4), "前置：锁已中毒");

        let guard = lock_or_poison(&arc);
        assert_eq!(*guard, vec![1, 2, 3, 4], "中毒不丢已写入的数据");
    }
}
