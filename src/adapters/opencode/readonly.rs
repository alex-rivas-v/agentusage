use std::{
    env,
    ffi::{c_char, c_int},
    fmt::Write as _,
    fs::{File, OpenOptions},
    io::Read,
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, ffi};

fn deny() -> c_int {
    // EROFS makes SQLite retry WAL and SHM opens in read-only mode.
    unsafe {
        *libc::__errno_location() = libc::EROFS;
    }
    -1
}

unsafe extern "C" fn open(path: *const c_char, flags: c_int, _: c_int) -> c_int {
    if flags & (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC) != 0 {
        return deny();
    }
    // SAFETY: SQLite passes a NUL-terminated path. Only return owned regular files.
    unsafe {
        let fd = libc::open(
            path,
            libc::O_RDONLY
                | libc::O_NOATIME
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return fd;
        }
        let mut st = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0
            || st.st_uid != libc::getuid()
            || st.st_mode & libc::S_IFMT != libc::S_IFREG
        {
            libc::close(fd);
            return deny();
        }
        fd
    }
}

unsafe extern "C" fn remove(_: *const c_char) -> c_int {
    deny()
}
unsafe extern "C" fn mkdir(_: *const c_char, _: libc::mode_t) -> c_int {
    deny()
}
unsafe extern "C" fn truncate(_: c_int, _: libc::off_t) -> c_int {
    deny()
}
unsafe extern "C" fn allocate(_: c_int, _: libc::off_t, _: libc::off_t) -> c_int {
    // SQLite calls posix_fallocate, which returns the error number directly.
    libc::EROFS
}
unsafe extern "C" fn write(_: c_int, _: *const libc::c_void, _: usize) -> isize {
    deny() as isize
}
unsafe extern "C" fn pwrite(_: c_int, _: *const libc::c_void, _: usize, _: libc::off_t) -> isize {
    deny() as isize
}
unsafe extern "C" fn pwrite64(
    _: c_int,
    _: *const libc::c_void,
    _: usize,
    _: libc::off64_t,
) -> isize {
    deny() as isize
}
unsafe extern "C" fn chmod(_: c_int, _: libc::mode_t) -> c_int {
    deny()
}
unsafe extern "C" fn chown(_: c_int, _: libc::uid_t, _: libc::gid_t) -> c_int {
    deny()
}

fn protect() -> bool {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    // SAFETY: The single-threaded CLI owns the bundled Unix VFS for its entire lifetime.
    // SQLite erases these function signatures and restores them in os_unix.c.
    *INSTALLED.get_or_init(|| unsafe {
        let vfs = ffi::sqlite3_vfs_find(c"unix".as_ptr());
        let Some(set) = vfs.as_ref().and_then(|v| v.xSetSystemCall) else {
            return false;
        };
        [
            (c"open", open as *const ()),
            (c"unlink", remove as *const ()),
            (c"rmdir", remove as *const ()),
            (c"mkdir", mkdir as *const ()),
            (c"ftruncate", truncate as *const ()),
            (c"fallocate", allocate as *const ()),
            (c"write", write as *const ()),
            (c"pwrite", pwrite as *const ()),
            (c"pwrite64", pwrite64 as *const ()),
            (c"fchmod", chmod as *const ()),
            (c"fchown", chown as *const ()),
        ]
        .into_iter()
        .all(|(name, callback)| {
            let func = std::mem::transmute::<*const (), unsafe extern "C" fn()>(callback);
            set(vfs, name.as_ptr(), Some(func)) == ffi::SQLITE_OK
        })
    })
}

fn database_path() -> Option<PathBuf> {
    let name = PathBuf::from(env::var_os("OPENCODE_DB").unwrap_or_else(|| "opencode.db".into()));
    if name.is_absolute() {
        return Some(name);
    }
    if name.as_os_str().is_empty() || name.as_os_str() == ":memory:" {
        return None;
    }
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|p| p.join(".local/share")))?;
    Some(data.join("opencode").join(name))
}

fn owned_regular(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    // SAFETY: getuid has no preconditions.
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } {
        return None;
    }
    Some(file)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fingerprint {
    dev: u64,
    ino: u64,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Fingerprint {
    fn new(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn sidecar_absent(path: &Path) -> bool {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOATIME | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(_) => false,
        Err(error) => error.raw_os_error() == Some(libc::ENOENT),
    }
}

fn sidecars_absent(path: &Path) -> bool {
    sidecar_absent(&sidecar(path, "-wal")) && sidecar_absent(&sidecar(path, "-shm"))
}

fn closed_wal_fingerprint(path: &Path) -> Option<Fingerprint> {
    if !sidecars_absent(path) {
        return None;
    }
    let mut file = owned_regular(path)?;
    let fingerprint = Fingerprint::new(&file.metadata().ok()?);
    let mut header = [0u8; 20];
    file.read_exact(&mut header).ok()?;
    (header[..16] == *b"SQLite format 3\0" && header[18] == 2 && header[19] == 2)
        .then_some(fingerprint)
}

fn immutable_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?immutable=1");
    uri
}

fn open_database(path: &Path, immutable: bool) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let db = if immutable {
        Connection::open_with_flags_and_vfs(
            immutable_uri(path),
            flags | OpenFlags::SQLITE_OPEN_URI,
            "unix",
        )
    } else {
        Connection::open_with_flags_and_vfs(path, flags, "unix")
    }
    .ok()?;
    db.busy_timeout(Duration::from_millis(250)).ok()?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY; PRAGMA query_only=ON; BEGIN;",
    )
    .ok()?;
    // Force the snapshot (including WAL access) before accepting any rows.
    db.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
        .ok()?;
    Some(db)
}

pub(super) struct Snapshot {
    db: Connection,
    immutable: Option<(PathBuf, Fingerprint)>,
}

impl Snapshot {
    pub(super) fn connection(&self) -> &Connection {
        &self.db
    }

    pub(super) fn is_immutable(&self) -> bool {
        self.immutable.is_some()
    }

    pub(super) fn stable(&self) -> bool {
        let Some((path, fingerprint)) = &self.immutable else {
            return true;
        };
        closed_wal_fingerprint(path).is_some_and(|current| current == *fingerprint)
    }
}

pub(super) fn connect() -> Option<Snapshot> {
    let path = database_path()?;
    if !protect() {
        return None;
    }
    if let Some(db) = open_database(&path, false) {
        return Some(Snapshot {
            db,
            immutable: None,
        });
    }
    let fingerprint = closed_wal_fingerprint(&path)?;
    let db = open_database(&path, true)?;
    Some(Snapshot {
        db,
        immutable: Some((path, fingerprint)),
    })
}

#[test]
fn unix_vfs_denies_mutations() {
    assert!(protect());
    // SAFETY: restore the signatures used by the bundled Unix VFS syscall table.
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(c"unix".as_ptr());
        let get = (*vfs).xGetSystemCall.unwrap();
        macro_rules! callback {
            ($name:expr, $signature:ty) => {
                std::mem::transmute::<unsafe extern "C" fn(), $signature>(
                    get(vfs, $name.as_ptr()).unwrap(),
                )
            };
        }
        let truncate = callback!(
            c"ftruncate",
            unsafe extern "C" fn(c_int, libc::off_t) -> c_int
        );
        let allocate = callback!(
            c"fallocate",
            unsafe extern "C" fn(c_int, libc::off_t, libc::off_t) -> c_int
        );
        let mkdir = callback!(
            c"mkdir",
            unsafe extern "C" fn(*const c_char, libc::mode_t) -> c_int
        );
        let rmdir = callback!(c"rmdir", unsafe extern "C" fn(*const c_char) -> c_int);
        assert_eq!(allocate(-1, 0, 1), libc::EROFS);
        let denied = |rc| {
            assert_eq!(rc, -1);
            assert_eq!(*libc::__errno_location(), libc::EROFS);
        };
        denied(truncate(-1, 0));
        denied(mkdir(c"".as_ptr(), 0));
        denied(rmdir(c"".as_ptr()));
        for (name, expected) in [
            (c"write", write as *const ()),
            (c"pwrite", pwrite as *const ()),
            (c"pwrite64", pwrite64 as *const ()),
        ] {
            assert_eq!(get(vfs, name.as_ptr()).unwrap() as *const (), expected);
        }
    }
}
