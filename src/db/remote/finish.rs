//! Redis and Turso interrupt the connection itself. A queued Cancel for one
//! request must lose that connection before the host starts another request.
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(super) struct Interrupt<D>(Arc<Mutex<Option<D>>>);

impl<D> Interrupt<D> {
    pub(super) fn new(driver: D) -> Self {
        Self(Arc::new(Mutex::new(Some(driver))))
    }

    pub(super) fn send<E>(&self, stop: impl FnOnce(&D) -> Result<(), E>) -> Result<(), E> {
        let driver = self.0.lock().unwrap();
        match driver.as_ref() {
            Some(driver) => stop(driver),
            None => Ok(()),
        }
    }

    /// Called before the terminal reply. Wait for an interrupt in progress,
    /// and disarm the ones the reader handed off that have yet to run.
    pub(super) fn finish(&self) {
        self.0.lock().unwrap().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_interrupt_cannot_reach_the_next_statement() {
        let active = Interrupt::new("session");
        let delayed = active.clone();
        active
            .send(|driver| {
                assert_eq!(*driver, "session");
                // The request cannot return this session while Cancel uses it.
                assert!(delayed.0.try_lock().is_err());
                Ok::<_, ()>(())
            })
            .unwrap();
        active.finish();
        delayed
            .send::<()>(|_| panic!("cancelled a reused session"))
            .unwrap();
    }
}
