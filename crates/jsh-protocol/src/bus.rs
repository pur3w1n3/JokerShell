use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use dashmap::DashSet;
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::schema::{Command, Event, Request};

/// UI ↔ Core 双向通道。
/// - 指令走 mpsc（单消费者，Core 侧顺序处理）
/// - 事件走 broadcast（多订阅者，UI 与日志可同时监听）
///
/// 取消标记的保留上限。request_id 单调递增且不会复用，超过上限的最旧标记
/// 会被淘汰，从而保证取消集合不随运行时长无界增长。
pub const DEFAULT_MAX_CANCELLATIONS: usize = 4096;

pub struct EventBus {
    cmd_tx: mpsc::Sender<Request<Command>>,
    cmd_rx: Mutex<Option<mpsc::Receiver<Request<Command>>>>,
    event_tx: broadcast::Sender<Event>,
    next_id: AtomicU64,
    cancelled: DashSet<u64>,
    /// 与 cancelled 配套的有界 FIFO，用于淘汰最旧的取消标记。
    cancel_order: std::sync::Mutex<VecDeque<u64>>,
    max_cancellations: usize,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self::with_cancellation_limit(capacity, DEFAULT_MAX_CANCELLATIONS)
    }

    /// 可自定义取消标记上限（测试或特殊场景使用）。
    pub fn with_cancellation_limit(capacity: usize, max_cancellations: usize) -> Self {
        // tokio 的 mpsc::channel(0) 会 panic，这里必须至少为 1。
        let capacity = capacity.max(1);
        let (cmd_tx, cmd_rx) = mpsc::channel(capacity);
        let (event_tx, _) = broadcast::channel(capacity.max(16));
        Self {
            cmd_tx,
            cmd_rx: Mutex::new(Some(cmd_rx)),
            event_tx,
            next_id: AtomicU64::new(1),
            cancelled: DashSet::new(),
            cancel_order: std::sync::Mutex::new(VecDeque::new()),
            max_cancellations: max_cancellations.max(1),
        }
    }

    /// 分配一个与命令 request_id 共用同一数值空间的关联 id。
    ///
    /// 直发路径（不经命令队列、但同样通过 EventBus 发响应事件，例如 FTP/SMB
    /// 列目录）必须从这里取 id：前端只有一个 requestId → 会话的映射表，
    /// 两套各自从 1 开始的计数器迟早会撞号并把响应归属到错误会话。
    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 发送指令并返回其 request_id。
    pub async fn send_command(&self, payload: Command) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // 通道满时等待，不丢指令。
        let _ = self.cmd_tx.send(Request::new(id, payload)).await;
        id
    }

    /// 尝试同步发送（用于不可 await 的上下文，如 Slint 回调）。
    pub fn try_send_command(&self, payload: Command) -> Option<u64> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.cmd_tx
            .try_send(Request::new(id, payload))
            .ok()
            .map(|_| id)
    }

    /// Core 侧取出下一条指令（仅首次调用可拿到 receiver）。
    pub async fn recv_command(&self) -> Option<Request<Command>> {
        let mut guard = self.cmd_rx.lock().await;
        let rx = guard.as_mut()?;
        rx.recv().await
    }

    pub fn publish(&self, event: Event) {
        // 无订阅者时 Err 可忽略。
        let _ = self.event_tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.event_tx.subscribe()
    }

    pub fn cancel(&self, request_id: u64) {
        // 与 clear_cancellation 共用 order 锁：cancelled 集合与 FIFO 的修改必须成对，
        // 否则两者交错会留下“在集合里但不在 FIFO 里”的永久标记（再也无法被淘汰）。
        let mut order = self
            .cancel_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 已存在则不重复入队，避免同一 id 在 FIFO 中残留多份。
        if !self.cancelled.insert(request_id) {
            return;
        }
        order.push_back(request_id);
        // 有界淘汰：request_id 单调递增且不复用，最旧的标记最早失去意义。
        while order.len() > self.max_cancellations {
            if let Some(oldest) = order.pop_front() {
                self.cancelled.remove(&oldest);
            }
        }
    }

    pub fn is_cancelled(&self, request_id: u64) -> bool {
        self.cancelled.contains(&request_id)
    }

    /// 请求完成/失败后清除取消标记；返回此前是否存在该标记。
    /// 调用方应在请求结束时调用，以便立即释放而不是等待 LRU 淘汰。
    pub fn clear_cancellation(&self, request_id: u64) -> bool {
        let mut order = self
            .cancel_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = self.cancelled.remove(&request_id).is_some();
        if removed {
            order.retain(|id| *id != request_id);
        }
        removed
    }

    /// 当前保留的取消标记数（不会超过创建时的上限）。
    pub fn cancelled_count(&self) -> usize {
        self.cancelled.len()
    }

    pub fn subscriber_count(&self) -> usize {
        self.event_tx.receiver_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_ids_increment_and_deliver_in_order() {
        let bus = EventBus::new(16);
        let a = bus.send_command(Command::Snapshot).await;
        let b = bus.send_command(Command::Snapshot).await;
        assert_eq!(b, a + 1);

        let first = bus.recv_command().await.unwrap();
        let second = bus.recv_command().await.unwrap();
        assert_eq!(first.request_id, a);
        assert_eq!(second.request_id, b);
    }

    #[tokio::test]
    async fn broadcast_reaches_all_subscribers() {
        let bus = EventBus::new(16);
        let mut s1 = bus.subscribe();
        let mut s2 = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);

        bus.publish(Event::Info {
            message: "hello".into(),
        });

        assert_eq!(
            s1.recv().await.unwrap(),
            Event::Info {
                message: "hello".into()
            }
        );
        assert_eq!(
            s2.recv().await.unwrap(),
            Event::Info {
                message: "hello".into()
            }
        );
    }

    #[tokio::test]
    async fn cancellation_is_observable() {
        let bus = EventBus::new(16);
        let id = bus.try_send_command(Command::Snapshot).unwrap();
        assert!(!bus.is_cancelled(id));
        bus.cancel(id);
        assert!(bus.is_cancelled(id));
        assert!(bus.clear_cancellation(id));
        assert!(!bus.is_cancelled(id));
        assert!(!bus.clear_cancellation(id));
    }

    #[test]
    fn zero_capacity_does_not_panic() {
        let bus = EventBus::new(0);
        assert!(bus.try_send_command(Command::Snapshot).is_some());
    }

    #[test]
    fn cancellations_are_bounded() {
        let bus = EventBus::with_cancellation_limit(16, 4);
        for id in 1..=10u64 {
            bus.cancel(id);
        }
        assert_eq!(bus.cancelled_count(), 4);
        // 最旧的 1..6 已被淘汰，最新的 7..10 仍有效。
        for id in 1..=6 {
            assert!(!bus.is_cancelled(id));
        }
        for id in 7..=10 {
            assert!(bus.is_cancelled(id));
        }
        // 重复取消同一个 id 不应重复占用配额。
        bus.cancel(10);
        assert_eq!(bus.cancelled_count(), 4);
    }

    /// 集合与 FIFO 必须一一对应：取消后再清除、再取消，不得留下
    /// “在集合里但不在 FIFO 里”的孤儿标记（那样永远不会被淘汰）。
    #[test]
    fn cancellation_marker_and_fifo_stay_consistent() {
        let bus = EventBus::with_cancellation_limit(16, 4);
        for id in 1..=6u64 {
            bus.cancel(id);
        }
        assert!(bus.clear_cancellation(5));
        bus.cancel(5);
        let order = bus.cancel_order.lock().unwrap();
        assert_eq!(order.len(), bus.cancelled.len(), "FIFO 与集合长度必须一致");
        assert!(order.iter().all(|id| bus.cancelled.contains(id)));
    }
}
