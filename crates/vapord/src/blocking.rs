//! All blocking daemon jobs use one Tokio task representation in the shipped binary.
use std::any::Any;
use tokio::task::{JoinError, JoinHandle};

type Output = Box<dyn Any + Send>;
type Job = Box<dyn FnOnce() -> Output + Send>;

/// Submits immediately, with the same panic, cancellation and detach semantics as a Tokio join handle.
pub(crate) fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = Result<T, JoinError>> {
    let handle = submit(Box::new(move || Box::new(work())));
    async move {
        let value = handle.await?;
        // The same T is used to construct and recover this private job's result.
        Ok(*value.downcast::<T>().expect("blocking job result type"))
    }
}

#[inline(never)]
fn submit(job: Job) -> JoinHandle<Output> {
    tokio::task::spawn_blocking(job)
}
