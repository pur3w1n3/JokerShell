use std::sync::atomic::{AtomicU64, Ordering};

/// 每类 ID 一个进程内计数器。计数器独立于类型存在，`ensure_after`
/// 才能把它推进到持久化数据的最大值之后（见 `SqliteStore::open`）。
macro_rules! new_id {
    ($name:ident, $counter:ident) => {
        static $counter: AtomicU64 = AtomicU64::new(1);

        #[derive(
            Debug,
            Clone,
            Copy,
            PartialEq,
            Eq,
            Hash,
            PartialOrd,
            Ord,
            serde::Serialize,
            serde::Deserialize,
        )]
        pub struct $name(pub u64);

        impl $name {
            /// 进程内单调递增的新 ID（从 1 开始）。
            pub fn next() -> Self {
                Self($counter.fetch_add(1, Ordering::Relaxed))
            }

            /// 把计数器推进到 `max_seen` 之后（不前进也不回退）。
            ///
            /// 进程重启后计数器又从 1 开始；若持久化数据里已有更小的 ID，
            /// 新建对象会复用旧 ID 并覆盖旧数据（典型的连接配置丢失）。
            /// 打开存储 / 恢复布局后调用本函数与磁盘上的最大值对齐。
            pub fn ensure_after(max_seen: u64) {
                let _ = $counter.fetch_max(max_seen.saturating_add(1), Ordering::Relaxed);
            }

            pub fn get(self) -> u64 {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0)
            }
        }
    };
}

new_id!(ProfileId, PROFILE_ID_COUNTER);
new_id!(SessionId, SESSION_ID_COUNTER);
new_id!(TabId, TAB_ID_COUNTER);
new_id!(TransferId, TRANSFER_ID_COUNTER);
new_id!(GroupId, GROUP_ID_COUNTER);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_monotonic() {
        let a = SessionId::next();
        let b = SessionId::next();
        assert_ne!(a, b);
        assert_eq!(b.get(), a.get() + 1);
    }

    #[test]
    fn ensure_after_advances_but_never_rewinds() {
        // 用 GroupId 避免与其它测试共用的类型互相干扰。
        let before = GroupId::next().get();
        GroupId::ensure_after(before + 1000);
        assert!(GroupId::next().get() > before + 1000);
        // 传入较小的值时不得回退，否则仍会复用旧 ID。
        GroupId::ensure_after(1);
        assert!(GroupId::next().get() > before + 1000);
    }

    #[test]
    fn display_is_readable() {
        assert_eq!(TabId(7).to_string(), "TabId(7)");
    }
}
