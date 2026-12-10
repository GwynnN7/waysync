use std::io;
use std::os::fd::{AsFd, BorrowedFd};

use console::Key;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::io::{read, retry_on_intr};
use rustix::process::{getpid, kill_process, Signal};
use rustix::termios::{tcgetattr, tcsetattr, OptionalActions};

// Let escape sequences arrive across separate reads while keeping Esc responsive.
const ESCAPE_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 50_000_000,
};

pub(super) fn read_key() -> io::Result<Key> {
    let stdin = io::stdin();
    let input = stdin.as_fd();
    let original = tcgetattr(input)?;
    let mut raw = original.clone();
    raw.make_raw();
    raw.output_modes = original.output_modes;
    tcsetattr(input, OptionalActions::Now, &raw)?;

    let key = decode_key(input);
    tcsetattr(input, OptionalActions::Now, &original)?;

    if matches!(&key, Err(error) if error.kind() == io::ErrorKind::Interrupted) {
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
            .write_all(b"\x1b[A\x1bOB\x1bOC\x1b[D\x1bOA\x1b[B\x1b[C\x1bODOB\r\x1b")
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
            Key::Escape,
        ] {
            assert_eq!(decode_key(input.as_fd()).unwrap(), expected);
        }
    }
}
