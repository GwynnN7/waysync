use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::Mutex;

use console::Key;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{read, retry_on_intr};
use rustix::process::{getpid, kill_process, Signal};
use rustix::termios::{tcgetattr, tcsetattr, OptionalActions, Termios};

// Let escape sequences arrive across separate reads while keeping Esc responsive.
const ESCAPE_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};

struct RawState {
    original: Termios,
    raw: Termios,
    depth: usize,
}

static RAW_STATE: Mutex<Option<RawState>> = Mutex::new(None);

/// Holds stdin in raw mode for an interactive menu loop so rapid key repeats
/// do not land in a cooked/echoing window between redraws.
pub(super) struct RawModeGuard {
    active: bool,
}

impl RawModeGuard {
    pub(super) fn enter() -> io::Result<Self> {
        let mut guard = RAW_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            state.depth += 1;
            return Ok(Self { active: true });
        }

        let stdin = io::stdin();
        let input = stdin.as_fd();
        let original = tcgetattr(input)?;
        let mut raw = original.clone();
        raw.make_raw();
        raw.output_modes = original.output_modes;
        tcsetattr(input, OptionalActions::Now, &raw)?;
        *guard = Some(RawState {
            original,
            raw,
            depth: 1,
        });
        Ok(Self { active: true })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = RAW_STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            state.depth = state.depth.saturating_sub(1);
            if state.depth == 0 {
                let stdin = io::stdin();
                let _ = tcsetattr(stdin.as_fd(), OptionalActions::Now, &state.original);
                *guard = None;
            }
        }
    }
}

/// Temporarily restore cooked terminal settings (e.g. for line-based prompts)
/// and re-apply raw mode when done.
pub(super) fn with_cooked_mode<T>(f: impl FnOnce() -> T) -> T {
    let saved = {
        let guard = RAW_STATE.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|state| (state.original.clone(), state.raw.clone()))
    };

    struct RestoreRaw(Option<Termios>);
    impl Drop for RestoreRaw {
        fn drop(&mut self) {
            if let Some(raw) = &self.0 {
                let stdin = io::stdin();
                let _ = tcsetattr(stdin.as_fd(), OptionalActions::Now, raw);
            }
        }
    }

    let _restore = if let Some((original, raw)) = saved {
        let stdin = io::stdin();
        let _ = tcsetattr(stdin.as_fd(), OptionalActions::Now, &original);
        RestoreRaw(Some(raw))
    } else {
        RestoreRaw(None)
    };

    f()
}

fn force_restore_termios() {
    let mut guard = RAW_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.take() {
        let stdin = io::stdin();
        let _ = tcsetattr(stdin.as_fd(), OptionalActions::Now, &state.original);
    }
}

pub(super) fn read_key() -> io::Result<Key> {
    let _raw = RawModeGuard::enter()?;
    let stdin = io::stdin();
    let key = decode_key(stdin.as_fd());

    if matches!(&key, Err(error) if error.kind() == io::ErrorKind::Interrupted) {
        // Restore termios, cursor visibility, and alternate screen before SIGINT
        // terminates the process without running Drop guards.
        force_restore_termios();
        super::restore_terminal_for_signal();
        kill_process(getpid(), Signal::INT)?;
    }
    key
}

fn decode_key(input: BorrowedFd<'_>) -> io::Result<Key> {
    Ok(match read_byte(input)? {
        b'\x1b' => match read_escape_byte(input)? {
            None => Key::Escape,
            Some(b'[' | b'O') => match read_escape_byte(input)? {
                Some(b'A') => Key::ArrowUp,
                Some(b'B') => Key::ArrowDown,
                Some(b'C') => Key::ArrowRight,
                Some(b'D') => Key::ArrowLeft,
                Some(0x20..=0x3f) => {
                    // Consume parameters in unhandled sequences before reading another key.
                    while let Some(0x20..=0x3f) = read_escape_byte(input)? {}
                    Key::Unknown
                }
                _ => Key::Unknown,
            },
            _ => Key::Unknown,
        },
        b'\r' | b'\n' => Key::Enter,
        b'\t' => Key::Tab,
        byte @ b' '..=b'~' => Key::Char(char::from(byte)),
        _ => Key::Unknown,
    })
}

fn read_escape_byte(input: BorrowedFd<'_>) -> io::Result<Option<u8>> {
    let mut fds = [PollFd::from_borrowed_fd(input, PollFlags::IN)];
    if retry_on_intr(|| poll(&mut fds, Some(&ESCAPE_TIMEOUT)))? == 0 {
        return Ok(None);
    }
    read_byte(input).map(Some)
}

fn read_byte(input: BorrowedFd<'_>) -> io::Result<u8> {
    let mut byte = [0];
    if retry_on_intr(|| read(input, &mut byte))? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    match byte[0] {
        // Restore the terminal settings before delivering SIGINT.
        b'\x03' => Err(io::ErrorKind::Interrupted.into()),
        byte => Ok(byte),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_normal_and_application_cursor_keys_from_the_same_input() {
        let (input, mut sender) = io::pipe().unwrap();
        sender
            .write_all(b"\x1b[A\x1bOB\x1bOC\x1b[D\x1bOA\x1b[B\x1b[C\x1bODOB\r\t\x1b")
            .unwrap();

        for expected in [
            Key::ArrowUp,
            Key::ArrowDown,
            Key::ArrowRight,
            Key::ArrowLeft,
            Key::ArrowUp,
            Key::ArrowDown,
            Key::ArrowRight,
            Key::ArrowLeft,
            Key::Char('O'),
            Key::Char('B'),
            Key::Enter,
            Key::Tab,
            Key::Escape,
        ] {
            assert_eq!(decode_key(input.as_fd()).unwrap(), expected);
        }
    }
}
