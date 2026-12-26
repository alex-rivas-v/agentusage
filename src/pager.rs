use std::{
    env,
    io::{self, IsTerminal, Write},
    os::fd::AsRawFd,
};

const PROMPT: &[u8] = b"-- More -- (Space/Down: next, q: quit)";

enum Key {
    Next,
    Quit,
    Ignore,
}

pub(crate) fn write(stdout: &io::Stdout, buffer: &[u8]) -> io::Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }
    let interactive = stdout.is_terminal()
        && io::stdin().is_terminal()
        && env::var_os("TERM").is_none_or(|term| term != "dumb");
    if !interactive {
        return unbuffered(stdout, buffer);
    }
    let page_lines = terminal_rows(stdout).saturating_sub(1).max(1);
    if line_count(buffer) <= page_lines {
        return unbuffered(stdout, buffer);
    }
    let Some(_raw) = RawMode::enable() else {
        return unbuffered(stdout, buffer);
    };
    let mut out = stdout.lock();
    let mut offset = 0;
    loop {
        let end = page_end(buffer, offset, page_lines);
        out.write_all(&buffer[offset..end])?;
        if end >= buffer.len() {
            break;
        }
        out.write_all(PROMPT)?;
        out.flush()?;
        loop {
            match read_key()? {
                Key::Next => break,
                Key::Quit => {
                    out.write_all(b"\r\x1b[2K")?;
                    out.flush()?;
                    return Ok(());
                }
                Key::Ignore => continue,
            }
        }
        out.write_all(b"\r\x1b[2K")?;
        offset = end;
    }
    out.flush()
}

fn unbuffered(stdout: &io::Stdout, buffer: &[u8]) -> io::Result<()> {
    let mut out = stdout.lock();
    out.write_all(buffer)?;
    out.flush()
}

fn line_count(buffer: &[u8]) -> usize {
    buffer.iter().filter(|&&byte| byte == b'\n').count()
}

fn page_end(buffer: &[u8], start: usize, lines: usize) -> usize {
    let mut position = start;
    let mut seen = 0;
    while position < buffer.len() && seen < lines {
        if buffer[position] == b'\n' {
            seen += 1;
        }
        position += 1;
    }
    if seen == lines {
        position
    } else {
        buffer.len()
    }
}

fn terminal_rows(stdout: &io::Stdout) -> usize {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes a winsize to the provided valid pointer.
    let ok = unsafe { libc::ioctl(stdout.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0;
    if ok && size.ws_row > 0 {
        return usize::from(size.ws_row);
    }
    env::var("LINES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&rows| rows > 0)
        .unwrap_or(24)
}

struct RawMode {
    original: libc::termios,
}

impl RawMode {
    fn enable() -> Option<Self> {
        let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: tcgetattr writes the current terminal settings to a valid pointer.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) } != 0 {
            return None;
        }
        let mut raw = original;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: tcsetattr reads a valid termios for the current stdin terminal.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
            return None;
        }
        Some(Self { original })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: restores the saved termios for the current stdin terminal.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.original);
        }
    }
}

fn read_byte() -> io::Result<u8> {
    loop {
        let mut byte = 0u8;
        // SAFETY: reads one byte into a valid local buffer from stdin.
        let read = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
        if read == 1 {
            return Ok(byte);
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "pager input closed",
            ));
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

fn read_byte_with_timeout(timeout_ms: i32) -> io::Result<Option<u8>> {
    let mut descriptor = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: polls one valid pollfd for stdin readability.
    let ready = unsafe { libc::poll(&mut descriptor, 1, timeout_ms) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(None);
        }
        return Err(error);
    }
    if ready == 0 {
        return Ok(None);
    }
    read_byte().map(Some)
}

fn read_key() -> io::Result<Key> {
    let first = read_byte()?;
    let key = match first {
        b' ' | b'\r' | b'\n' | b'f' | b'F' => Key::Next,
        b'q' | b'Q' | 3 => Key::Quit,
        0x1b => match read_byte_with_timeout(50)? {
            Some(b'[') => {
                let second = read_byte_with_timeout(50)?;
                let third = read_byte_with_timeout(50)?;
                match (second, third) {
                    (Some(b'B'), _) | (Some(b'6'), Some(b'~')) => Key::Next,
                    _ => Key::Ignore,
                }
            }
            _ => Key::Ignore,
        },
        _ => Key::Ignore,
    };
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::{line_count, page_end};

    #[test]
    fn pages_end_after_the_requested_newlines_and_preserve_remaining_lines() {
        let buffer = b"one\ntwo\nthree\nfour\n";
        assert_eq!(line_count(buffer), 4);
        let first = page_end(buffer, 0, 2);
        assert_eq!(&buffer[..first], b"one\ntwo\n");
        let second = page_end(buffer, first, 2);
        assert_eq!(second, buffer.len());
        assert_eq!(page_end(buffer, 0, 10), buffer.len());
    }
}
