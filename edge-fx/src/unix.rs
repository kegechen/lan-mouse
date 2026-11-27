//! Helpers shared by the Unix overlays: a self-pipe to wake the effect thread
//! and poll().

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;

use crate::Waker;

/// self-pipe to wake the effect thread out of poll()
pub(crate) struct Pipe {
    pub rd: OwnedFd,
    pub wr: RawFd,
}

impl Pipe {
    pub fn new() -> io::Result<Self> {
        let mut fds = [0; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // the write end is leaked on purpose: wakers may outlive the backend
        Ok(Self {
            rd: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            wr: fds[1],
        })
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        while unsafe { libc::read(self.rd.as_raw_fd(), buf.as_mut_ptr() as *mut _, buf.len()) } > 0 {}
    }
}

/// poll `fds` for input; true per fd that is readable (or hung up)
pub(crate) fn poll_in(fds: &[RawFd], timeout: Option<Duration>) -> Vec<bool> {
    let mut p: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // rounded up: a timeout below 1 ms must not turn into a busy loop
    let ms = timeout.map_or(-1, |t| t.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32);
    let r = unsafe { libc::poll(p.as_mut_ptr(), p.len() as libc::nfds_t, ms) };
    if r <= 0 {
        return vec![false; fds.len()];
    }
    p.iter()
        .map(|p| p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
        .collect()
}

pub(crate) fn pipe_waker(wr: RawFd) -> Waker {
    Box::new(move || unsafe {
        let _ = libc::write(wr, [1u8].as_ptr() as *const _, 1);
    })
}
