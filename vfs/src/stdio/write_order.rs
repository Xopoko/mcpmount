use std::io;

#[derive(Default)]
pub(super) struct WriteOrder(Option<tokio::sync::oneshot::Receiver<()>>);

impl WriteOrder {
    pub(super) fn queue(
        &mut self,
        write: impl Future<Output = io::Result<()>> + Send + 'static,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        // rmcp calls send() in message order but polls its futures in separate tasks.
        let (complete, next) = tokio::sync::oneshot::channel();
        let previous = self.0.replace(next);
        async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let result = write.await;
            drop(complete);
            result
        }
    }
}
