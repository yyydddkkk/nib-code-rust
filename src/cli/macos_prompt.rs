//! Own the canonical terminal's UTF-8 erase mode only during the ask prompt.
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
    sys::{
        signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction},
        termios::{InputFlags, LocalFlags, SetArg, Termios, tcgetattr, tcsetattr},
    },
    unistd::read,
};
use std::{
    io::{self, Stdin, Write},
    os::fd::AsFd,
    sync::atomic::{AtomicI32, Ordering},
};

static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn interrupt(signal: i32) {
    // The handler never touches terminal state, allocates or locks.
    let _ = INTERRUPTED.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

pub(super) struct InputMode<'a> {
    stdin: &'a Stdin,
    saved: Option<Termios>,
    actions: Vec<(Signal, SigAction)>,
}

impl<'a> InputMode<'a> {
    pub(super) fn enable(stdin: &'a Stdin) -> io::Result<Option<Self>> {
        let saved = tcgetattr(stdin)?;
        if !saved.local_flags.contains(LocalFlags::ICANON) {
            return Ok(None);
        }
        // Keep identical canonical EOF behavior without taking ownership of
        // terminal settings or signal dispositions we don't need to change.
        if saved.input_flags.contains(InputFlags::IUTF8) {
            return Ok(Some(Self {
                stdin,
                saved: None,
                actions: Vec::new(),
            }));
        }
        let mut enabled = saved.clone();
        enabled.input_flags.insert(InputFlags::IUTF8);
        INTERRUPTED.store(0, Ordering::Relaxed);
        let mut mode = Self {
            stdin,
            saved: Some(saved),
            actions: Vec::new(),
        };
        let action = SigAction::new(
            SigHandler::Handler(interrupt),
            SaFlags::empty(),
            SigSet::empty(),
        );
        for signal in [
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGHUP,
            Signal::SIGQUIT,
        ] {
            // SAFETY: the handler only modifies a lock-free atomic. The
            // one-shot CLI prompt runs before other signal handlers/workers.
            let previous = unsafe { sigaction(signal, &action)? };
            mode.actions.push((signal, previous));
        }
        if let Err(error) = tcsetattr(stdin, SetArg::TCSANOW, &enabled) {
            mode.finish()?;
            return Err(error.into());
        }
        Ok(Some(mode))
    }

    pub(super) fn read(&self) -> io::Result<Vec<u8>> {
        let mut buffer = [0; 4096];
        let mut fds = [PollFd::new(self.stdin.as_fd(), PollFlags::POLLIN)];
        loop {
            if INTERRUPTED.load(Ordering::Relaxed) != 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // A bounded wait closes the race if the signal arrives immediately
            // before poll rather than interrupting the call itself.
            let timeout = self.saved.as_ref().map(|_| 100_u16);
            match poll(&mut fds, timeout) {
                Ok(0) | Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            if INTERRUPTED.load(Ordering::Relaxed) != 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            match read(self.stdin, &mut buffer) {
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(error.into()),
                Ok(0) => {
                    // Canonical EOF (Ctrl+D) isn't echoed as a line break.
                    writeln!(io::stderr())?;
                    return Ok(Vec::new());
                }
                Ok(n) => return Ok(buffer[..n].to_vec()),
            }
        }
    }

    fn restore(&mut self) -> io::Result<()> {
        if let Some(saved) = &self.saved {
            // A second termination signal must not strand IUTF8 on the tty.
            loop {
                match tcsetattr(self.stdin, SetArg::TCSANOW, saved) {
                    Err(Errno::EINTR) => continue,
                    result => break result?,
                }
            }
            self.saved = None;
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        let restored = self.restore();
        drop(self);
        if let Ok(signal) = Signal::try_from(INTERRUPTED.swap(0, Ordering::Relaxed)) {
            // The prior disposition is installed again; preserve normal Unix
            // signal termination rather than returning an application error.
            raise(signal)?;
            return Err(io::ErrorKind::Interrupted.into());
        }
        restored
    }
}

impl Drop for InputMode<'_> {
    fn drop(&mut self) {
        let _ = self.restore();
        for (signal, previous) in self.actions.drain(..) {
            // SAFETY: restore the original action for this exact signal, saved
            // by enable(), before returning to the rest of the CLI.
            let _ = unsafe { sigaction(signal, &previous) };
        }
    }
}
