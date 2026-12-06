use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

#[derive(Clone, Default)]
pub(crate) struct RequestWrite(Arc<Mutex<RequestState>>);

#[derive(Default)]
enum RequestState {
    #[default]
    Pending,
    Queued(Weak<Queue>),
    Started,
    Skipped,
}

#[derive(Clone)]
#[cfg(any(windows, target_os = "macos"))]
pub(crate) struct SkippedWrite;

impl RequestWrite {
    fn enqueue(&self, queue: &Arc<Queue>) -> bool {
        let mut state = self.0.lock().unwrap();
        if matches!(*state, RequestState::Skipped) {
            return false;
        }
        *state = RequestState::Queued(Arc::downgrade(queue));
        true
    }

    fn start(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        if !matches!(*state, RequestState::Queued(_)) {
            return false;
        }
        *state = RequestState::Started;
        true
    }

    pub(crate) fn skip_if_unstarted(&self) -> bool {
        let queued = {
            let mut state = self.0.lock().unwrap();
            if matches!(*state, RequestState::Started) {
                return false;
            }
            std::mem::replace(&mut *state, RequestState::Skipped)
        };
        if let RequestState::Queued(queue) = queued
            && let Some(queue) = queue.upgrade()
        {
            queue.writes.lock().unwrap().retain(|write| {
                !write
                    .request
                    .as_ref()
                    .is_some_and(|queued| Arc::ptr_eq(&queued.0, &self.0))
            });
        }
        true
    }
}

pub(super) struct WriteOrder {
    queue: Arc<Queue>,
    writer: JoinHandle<()>,
}

#[derive(Default)]
struct Queue {
    writes: Mutex<VecDeque<Write>>,
    ready: Notify,
}

struct Write {
    request: Option<RequestWrite>,
    send: Pin<Box<dyn Future<Output = io::Result<()>> + Send>>,
    result: oneshot::Sender<io::Result<()>>,
}

impl Queue {
    async fn run(&self) {
        loop {
            let write = self.writes.lock().unwrap().pop_front();
            let Some(write) = write else {
                self.ready.notified().await;
                continue;
            };
            // While the server stops reading, at most one write can stall.
            // Unstarted requests leave the queue on cancellation. All other
            // queued cancels refer to requests the pipe already accepted.
            if write.request.as_ref().is_none_or(RequestWrite::start) {
                let _ = write.result.send(write.send.await);
            }
        }
    }
}

impl WriteOrder {
    pub(super) fn new() -> Self {
        let queue = Arc::new(Queue::default());
        let work = queue.clone();
        let writer = tokio::spawn(async move { work.run().await });
        Self { queue, writer }
    }

    pub(super) fn queue(
        &self,
        request: Option<RequestWrite>,
        send: impl Future<Output = io::Result<()>> + Send + 'static,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        // rmcp calls send() in message order but polls its futures in separate tasks.
        let (result, done) = oneshot::channel();
        let mut writes = self.queue.writes.lock().unwrap();
        if request
            .as_ref()
            .is_none_or(|request| request.enqueue(&self.queue))
        {
            writes.push_back(Write {
                request,
                send: Box::pin(send),
                result,
            });
            self.queue.ready.notify_one();
        }
        async move {
            done.await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "stdio write discarded",
                ))
            })
        }
    }

    pub(super) fn close(&self) {
        self.writer.abort();
        self.queue.writes.lock().unwrap().clear();
    }
}

impl Drop for WriteOrder {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn cancellation_removes_an_unstarted_request() {
        let order = WriteOrder::new();
        let (release, blocked) = oneshot::channel();
        let first = order.queue(None, async move {
            blocked.await.unwrap();
            Ok(())
        });
        let request = RequestWrite::default();
        let skipped = order.queue(Some(request.clone()), async {
            panic!("wrote cancelled request")
        });
        assert!(request.skip_if_unstarted());
        assert_eq!(skipped.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);

        let pending = RequestWrite::default();
        assert!(pending.skip_if_unstarted());
        let skipped = order.queue(Some(pending), async { panic!("wrote late request") });
        assert_eq!(skipped.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);

        release.send(()).unwrap();
        first.await.unwrap();
        order.queue(None, async { Ok(()) }).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_request_precedes_its_cancel_even_when_the_pipe_stalls() {
        let (writer, mut reader) = tokio::io::duplex(1);
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let order = WriteOrder::new();
        let request = RequestWrite::default();
        let first = order.queue(Some(request.clone()), {
            let writer = writer.clone();
            async move { writer.lock().await.write_all(b"request\n").await }
        });
        assert_eq!(reader.read_u8().await.unwrap(), b'r');
        assert!(!request.skip_if_unstarted());
        let cancel = order.queue(None, {
            let writer = writer.clone();
            async move { writer.lock().await.write_all(b"cancel\n").await }
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancel)
                .await
                .is_err()
        );

        let next = order.queue(None, async move {
            writer.lock().await.write_all(b"next\n").await
        });
        let mut rest = [0; b"equest\ncancel\nnext\n".len()];
        reader.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"equest\ncancel\nnext\n");
        first.await.unwrap();
        next.await.unwrap();
    }
}
