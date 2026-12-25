use tokio::task::JoinHandle;

/// A spawned task that ends when its handle is dropped, so an abandoned
/// recording never leaves a transcription running.
pub(crate) struct Task<T>(pub JoinHandle<T>);

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}
