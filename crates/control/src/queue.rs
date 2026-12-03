//! 一个连接待发的消息：收事件的一方只往里放，不等客户端；写的一方逐条取出发送。

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};

use hs_dlx_app::TaskId;
use tokio::sync::Notify;

/// 待发的通知最多多少条；客户端收得太慢、超过时断开。
pub const MAX_EVENTS: usize = 1024;

/// 待发的通知满了。
#[derive(Debug)]
pub struct Full;

#[derive(Default)]
pub struct Queue {
    inner: Mutex<Inner>,
    /// 有要发的了，或不再有了
    ready: Notify,
    /// 发出了一条答复
    replied: Notify,
}

#[derive(Default)]
struct Inner {
    items: VecDeque<Item>,
    /// `items` 第一条的序号，从 0 起随取出递增
    first: u64,
    /// 各任务还能就地换成更新的进度的那条的序号
    progress: HashMap<TaskId, u64>,
    replies: usize,
    closed: bool,
}

struct Item {
    text: String,
    reply: bool,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .expect("持锁时只改队列，不会 panic 留下中毒的锁")
    }

    /// 放一条通知；`task` 为它说的任务：之前还没发的进度留在原处、不再换，之后的进度排在它后面。
    pub fn event(&self, task: Option<TaskId>, text: String) -> Result<(), Full> {
        let mut inner = self.lock();
        if let Some(task) = task {
            inner.progress.remove(&task);
        }
        inner.push_event(text)?;
        self.ready.notify_one();
        Ok(())
    }

    /// 放任务 `task` 的进度；上一条进度还没发、其后也没有这个任务的别的通知时换掉它。
    pub fn progress(&self, task: TaskId, text: String) -> Result<(), Full> {
        let mut inner = self.lock();
        if let Some(number) = inner.progress.get(&task) {
            let at = usize::try_from(number - inner.first).expect("队列的长度放得进 usize");
            inner.items[at].text = text;
            return Ok(());
        }
        inner.push_event(text)?;
        let number = inner.first + inner.items.len() as u64 - 1;
        inner.progress.insert(task, number);
        self.ready.notify_one();
        Ok(())
    }

    /// 放一条答复。条数由调用方限（见 [`Queue::replies`]）。
    pub fn reply(&self, text: String) {
        let mut inner = self.lock();
        inner.items.push_back(Item { text, reply: true });
        inner.replies += 1;
        self.ready.notify_one();
    }

    /// 还没发出的答复条数。
    pub fn replies(&self) -> usize {
        self.lock().replies
    }

    /// 等到又发出了一条答复。
    pub async fn replied(&self) {
        self.replied.notified().await;
    }

    /// 不再放了：取完已有的之后 [`Queue::next`] 为 None。
    pub fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    /// 取出下一条，没有时等；只由一个任务取。
    pub async fn next(&self) -> Option<String> {
        loop {
            {
                let mut inner = self.lock();
                if let Some(item) = inner.items.pop_front() {
                    let number = inner.first;
                    inner.first += 1;
                    inner.progress.retain(|_, at| *at != number);
                    if item.reply {
                        inner.replies -= 1;
                        self.replied.notify_one();
                    }
                    return Some(item.text);
                }
                if inner.closed {
                    return None;
                }
            }
            self.ready.notified().await;
        }
    }
}

impl Inner {
    fn push_event(&mut self, text: String) -> Result<(), Full> {
        if self.items.len() - self.replies >= MAX_EVENTS {
            return Err(Full);
        }
        self.items.push_back(Item { text, reply: false });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn drain(queue: &Queue) -> Vec<String> {
        queue.close();
        let mut texts = Vec::new();
        while let Some(text) = queue.next().await {
            texts.push(text);
        }
        texts
    }

    #[tokio::test]
    async fn progress_is_replaced_but_never_crosses_a_change_of_the_same_task() {
        let (a, b) = (TaskId(1), TaskId(2));
        let queue = Queue::default();
        queue.event(None, "开头".into()).unwrap();
        queue.progress(a, "a1".into()).unwrap();
        queue.progress(b, "b1".into()).unwrap();
        assert_eq!(queue.next().await.as_deref(), Some("开头"));
        queue.progress(a, "a2".into()).unwrap();
        queue.event(Some(a), "a 变了".into()).unwrap();
        queue.progress(a, "a3".into()).unwrap();
        queue.progress(b, "b2".into()).unwrap();
        queue.progress(a, "a4".into()).unwrap();
        assert_eq!(drain(&queue).await, ["a2", "b2", "a 变了", "a4"]);
    }

    #[tokio::test]
    async fn only_notifications_count_towards_the_limit() {
        let queue = Queue::default();
        queue.reply("答复".into());
        for _ in 0..MAX_EVENTS {
            queue.event(None, String::new()).unwrap();
        }
        assert!(queue.event(None, String::new()).is_err());
        // 取走的是答复，不腾出通知的位置
        assert_eq!(queue.next().await.as_deref(), Some("答复"));
        assert!(queue.progress(TaskId(1), String::new()).is_err());
        assert_eq!(queue.next().await.as_deref(), Some(""));
        queue.progress(TaskId(1), String::new()).unwrap();
    }
}
