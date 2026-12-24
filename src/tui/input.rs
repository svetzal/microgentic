//! Waiting for terminal input without reading it.
//!
//! crossterm's Unix reader loops on `read(2)` until it has parsed an event.
//! A descriptor at end of file, or in error, returns at once with nothing,
//! so once the terminal has gone (its emulator quit, or the parent that held
//! the pseudo-terminal exited) `event::poll` never returns and the process
//! spins on one core. The wait here is therefore a `poll(2)` on standard
//! input, which reports a hang-up or an invalid descriptor without reading.
//! crossterm reads only after the wait, and only with a zero timeout.
//!
//! Standard input is the right descriptor because the conversation refuses
//! to start unless it is a terminal, and crossterm reads standard input
//! whenever it is one (it opens `/dev/tty` only otherwise).
use std::io;
use std::time::Duration;

/// What a wait for input found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wait {
    /// Bytes are ready for crossterm to read.
    Ready,
    /// The wait ended with nothing to read.
    Idle,
    /// The terminal has gone: its other end hung up, it reported an error,
    /// or standard input is not an open descriptor.
    Closed,
}

/// Wait up to `timeout` for input on standard input.
#[cfg(unix)]
pub(super) fn wait(timeout: Duration) -> io::Result<Wait> {
    let epoch = std::time::Instant::now();
    wait_on_with(
        libc::STDIN_FILENO,
        timeout,
        || epoch.elapsed(),
        |descriptor, millis| {
            // SAFETY: descriptor points to one initialized pollfd that stays valid
            // throughout poll; the count describes exactly that one descriptor.
            let ready = unsafe { libc::poll(descriptor, 1, millis) };
            if ready >= 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        },
    )
}

#[cfg(unix)]
fn wait_on_with(
    fd: std::os::fd::RawFd,
    timeout: Duration,
    mut now: impl FnMut() -> Duration,
    mut poll: impl FnMut(&mut libc::pollfd, libc::c_int) -> io::Result<()>,
) -> io::Result<Wait> {
    let deadline = now() + timeout;
    loop {
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let left = deadline.saturating_sub(now());
        let millis =
            libc::c_int::try_from(left.as_micros().div_ceil(1_000)).unwrap_or(libc::c_int::MAX);
        match poll(&mut descriptor, millis) {
            Ok(()) => return Ok(classify(descriptor.revents)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Wait up to `timeout` for input, through crossterm where `poll(2)` is
/// not available.
#[cfg(not(unix))]
pub(super) fn wait(timeout: Duration) -> io::Result<Wait> {
    Ok(if crossterm::event::poll(timeout)? {
        Wait::Ready
    } else {
        Wait::Idle
    })
}

/// What the returned events of a `poll(2)` on the terminal mean. A hang-up
/// wins over readable bytes: nobody is left to see their effect.
#[cfg(unix)]
fn classify(revents: libc::c_short) -> Wait {
    if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        Wait::Closed
    } else if revents & libc::POLLIN != 0 {
        Wait::Ready
    } else {
        Wait::Idle
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_hang_up_closes_even_with_bytes_waiting() {
        for events in [libc::POLLIN | libc::POLLHUP, libc::POLLHUP] {
            let state = wait_on_with(
                42,
                Duration::ZERO,
                || Duration::ZERO,
                |descriptor, _| {
                    descriptor.revents = events;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(state, Wait::Closed);
        }
    }

    #[test]
    fn an_error_or_invalid_descriptor_closes() {
        assert_eq!(classify(libc::POLLERR), Wait::Closed);
        assert_eq!(classify(libc::POLLNVAL), Wait::Closed);
    }

    #[test]
    fn interrupted_wait_only_spends_the_remaining_timeout_and_returns_idle() {
        let fd = 42;
        let now = Cell::new(Duration::ZERO);
        let mut waits = Vec::new();
        let state = wait_on_with(
            fd,
            Duration::from_millis(30),
            || now.get(),
            |descriptor, millis| {
                assert_eq!(descriptor.fd, fd);
                assert_eq!(descriptor.events, libc::POLLIN);
                waits.push(millis);
                if waits.len() == 1 {
                    now.set(Duration::from_millis(12));
                    Err(io::Error::from(io::ErrorKind::Interrupted))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap();
        assert_eq!(state, Wait::Idle);
        assert_eq!(waits, [30, 18], "a signal must not restart the timeout");
    }

    #[test]
    fn typed_input_is_ready_on_the_first_poll() {
        let fd = 42;
        let mut requests = Vec::new();
        let state = wait_on_with(
            fd,
            Duration::from_millis(30),
            || Duration::ZERO,
            |descriptor, millis| {
                requests.push((descriptor.fd, descriptor.events, millis));
                descriptor.revents = libc::POLLIN;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(state, Wait::Ready);
        assert_eq!(requests, [(fd, libc::POLLIN, 30)]);
    }
}
