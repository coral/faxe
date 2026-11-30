//! Background threads, and containment of panics inside them.
use super::*;

pub(super) type Work = Box<dyn FnOnce() -> Request + Send>;
pub(super) struct BlockingPool {
    pub(super) sender: Option<channel::Sender<Work>>,
    pub(super) workers: Vec<thread::JoinHandle<()>>,
}
impl BlockingPool {
    pub(super) fn new(completion: channel::Sender<Internal>) -> Result<Self> {
        let (sender, receiver) = channel::bounded::<Work>(64);
        let mut pool = Self {
            sender: Some(sender),
            workers: Vec::new(),
        };
        for index in 0..2 {
            let receiver = receiver.clone();
            let completion = completion.clone();
            pool.workers.push(
                thread::Builder::new()
                    .name(format!("faxe-io-{index}"))
                    .spawn(move || {
                        for work in receiver {
                            let request = complete(work);
                            let _ = completion.send(Internal::Finished(request));
                        }
                    })?,
            );
        }
        Ok(pool)
    }
}
impl Drop for BlockingPool {
    fn drop(&mut self) {
        self.sender.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}
fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "background task panicked".into())
}

/// Runs the fallible part of a background task. A panic in a codec or in the
/// PDF library on one malformed file becomes that task's error, so its normal
/// completion still runs and releases whatever the task was holding.
pub(super) fn guarded<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|panic| Err(Error::Panicked(panic_message(panic))))
}

/// Last line of defence for a panic outside [`guarded`]: report it and keep
/// the engine, its calls and its receiver alive.
pub(super) fn complete(work: impl FnOnce() -> Request) -> Request {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let message = panic_message(panic);
        Box::new(move |a: &mut Actor| a.error(Error::Panicked(message)))
    })
}
