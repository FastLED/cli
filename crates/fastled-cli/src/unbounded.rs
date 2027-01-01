//! Waits with no deadline, on purpose.
//!
//! kernal-api deprecates its unbounded waits in favour of bounded ones. The
//! callers here wait on things with no sensible upper bound: a command that
//! serves until interrupted, a channel of a terminal or browser session that
//! may stay idle for hours, and a lock another process holds while it installs
//! a toolchain. Each keeps the behaviour it had before the upgrade. Every such
//! wait goes through this module, so it is the one place that allows the
//! deprecation and the one list to revisit if a deadline is wanted.
#![allow(deprecated)]

use std::fs::File;
use std::future::Future;
use std::io;
use std::time::Duration;

use kernal_api::async_engine::{
    BlockingSendError, Receiver, Runtime, SendError, Sender, UnboundedReceiver,
};
use kernal_api::platform::fs::{FileLock, OwnedFileLock};

pub(crate) fn run<F: Future>(runtime: &Runtime, future: F) -> F::Output {
    runtime.run(future)
}

pub(crate) async fn recv<T>(receiver: &mut Receiver<T>) -> Option<T> {
    receiver.recv().await
}

pub(crate) async fn recv_unbounded<T>(receiver: &mut UnboundedReceiver<T>) -> Option<T> {
    receiver.recv().await
}

pub(crate) async fn send<T>(sender: &Sender<T>, value: T) -> Result<(), SendError<T>> {
    sender.send(value).await
}

/// Block until the value is queued. `Err` means it never will be: the receiver
/// is gone, or this thread is inside a runtime.
pub(crate) fn blocking_send<T>(sender: &Sender<T>, mut value: T) -> Result<(), ()> {
    loop {
        match sender.blocking_send(value, Duration::from_secs(60)) {
            Ok(()) => return Ok(()),
            Err(BlockingSendError::TimedOut(unsent)) => value = unsent,
            Err(_) => return Err(()),
        }
    }
}

pub(crate) fn lock_exclusive(file: &File) -> io::Result<FileLock<'_>> {
    kernal_api::platform::fs::lock_exclusive(file)
}

pub(crate) fn lock_exclusive_owned(file: File) -> io::Result<OwnedFileLock> {
    kernal_api::platform::fs::lock_exclusive_owned(file)
}
