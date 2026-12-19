use std::{
    env,
    ffi::OsStr,
    io::{self, BufRead, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(super) fn command(executable: &OsStr) -> Command {
    let mut cmd = Command::new(executable);
    cmd.env_clear()
        .env(
            "PATH",
            env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // Keep helpers in the group even if a descendant tries to daemonize.
    // SAFETY: only stack data and prctl syscalls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let insn = |code: u32, jt, k| libc::sock_filter {
                code: code as u16,
                jt,
                jf: 0,
                k,
            };
            let mut filters = [
                insn(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0),
                insn(
                    libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                    2,
                    libc::SYS_setsid as u32,
                ),
                insn(
                    libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K,
                    1,
                    libc::SYS_setpgid as u32,
                ),
                insn(libc::BPF_RET | libc::BPF_K, 0, libc::SECCOMP_RET_ALLOW),
                insn(
                    libc::BPF_RET | libc::BPF_K,
                    0,
                    libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
                ),
            ];
            let program = libc::sock_fprog {
                len: filters.len() as u16,
                filter: filters.as_mut_ptr(),
            };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

pub(super) struct Group(pub Child);

impl Group {
    pub fn spawn(cmd: &mut Command) -> Result<Self, &'static str> {
        cmd.spawn().map(Self).map_err(|_| "remote_unavailable")
    }

    pub fn wait(&mut self, deadline: Instant) -> Result<Option<i32>, &'static str> {
        loop {
            if Instant::now() >= deadline {
                return Err("remote_timeout");
            }
            if let Some(status) = self.0.try_wait().map_err(|_| "remote_unavailable")? {
                return Ok(status.code());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn stdout(&mut self, deadline: Instant) -> Result<Output, &'static str> {
        let pipe = self.0.stdout.take().ok_or("remote_unavailable")?;
        Ok(Output { pipe, deadline })
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: each command starts its own group. Helpers may outlive its leader.
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

pub(super) struct Output {
    pipe: ChildStdout,
    deadline: Instant,
}

impl Read for Output {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let mut fd = libc::pollfd {
            fd: self.pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let left = self.deadline.saturating_duration_since(Instant::now());
        // SAFETY: the pipe stays open and has exactly one reader.
        let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis() as i32) };
        if ready < 0 {
            return Err(io::Error::last_os_error());
        }
        if ready == 0 || left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.pipe.read(bytes)
    }
}

pub(super) fn read_error(error: io::Error) -> &'static str {
    if error.kind() == io::ErrorKind::TimedOut {
        "remote_timeout"
    } else {
        "remote_unavailable"
    }
}

pub(super) fn line(reader: &mut impl BufRead, max: usize) -> Result<Vec<u8>, &'static str> {
    let mut data = Vec::new();
    reader
        .take(max as u64 + 2)
        .read_until(b'\n', &mut data)
        .map_err(read_error)?;
    if data.is_empty() {
        return Err("remote_unavailable");
    }
    if data.pop() != Some(b'\n') || data.len() > max {
        return Err("remote_malformed");
    }
    Ok(data)
}
