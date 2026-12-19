use std::{
    env,
    fs::{self, File, Metadata, OpenOptions, Permissions},
    io::{self, ErrorKind, IsTerminal, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{CurlClient, capture_stdout, process, valid_token, verify};

const STORE_ERROR: &str = "Secret Service unavailable or locked. Check secret-tool and your keyring, or supply OPENCODE_USAGE_KEY for reporting.";
const INPUT_ERROR: &str =
    "Use an interactive terminal for setup, or supply OPENCODE_USAGE_KEY for reporting.";
const FILE_ERROR: &str = "Could not safely access the AgentUsage credentials file. Check ownership and permissions: directory 0700, file 0600, no symlinks at ~/.config/agentusage/credentials.json.";
const FILE_WRITE_ERROR: &str = "Could not save the key in ~/.config/agentusage/credentials.json. Check ownership and permissions: directory 0700, file 0600, no symlinks. No key was saved.";
const FILE_REMOVE_ERROR: &str = "Could not remove the AgentUsage credentials file. Check ownership and permissions: directory 0700, file 0600, no symlinks at ~/.config/agentusage/credentials.json.";
const MAX_CREDENTIAL_BYTES: u64 = 8192;

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCredential {
    api_key: String,
}

// Search without --unlock so a report cannot prompt to unlock a keyring.
fn secret_tool(action: &str, key: Option<&str>) -> Result<String, &'static str> {
    let mut command = process::command("secret-tool".as_ref());
    for name in ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("SECRET_BACKEND", "service").arg(action);
    if key.is_some() {
        command
            .arg("--label=AgentUsage OpenCode usage")
            .stdin(Stdio::piped());
    }
    command.args(["application", "agentusage", "purpose", "opencode-usage"]);
    let (status, output) =
        capture_stdout(&mut command, 8192, Duration::from_secs(5), key).map_err(|_| STORE_ERROR)?;
    if status != Some(0) {
        return Err(STORE_ERROR);
    }
    String::from_utf8(output).map_err(|_| STORE_ERROR)
}

fn stored_key() -> Result<Option<String>, &'static str> {
    let output = secret_tool("search", None)?;
    if output.is_empty() {
        return Ok(None);
    }
    let mut keys = output
        .lines()
        .filter_map(|line| line.strip_prefix("secret = "));
    let key = keys
        .next()
        .filter(|key| valid_token(key))
        .ok_or(STORE_ERROR)?;
    if keys.next().is_some() {
        return Err(STORE_ERROR);
    }
    Ok(Some(key.to_owned()))
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and returns the caller's effective UID.
    unsafe { libc::geteuid() }
}

fn path_metadata(path: &Path) -> Result<Option<Metadata>, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(FILE_ERROR),
    }
}

fn check_dir(path: &Path, required_mode: Option<u32>) -> Result<bool, &'static str> {
    let Some(metadata) = path_metadata(path)? else {
        return Ok(false);
    };
    if metadata.file_type().is_symlink()
        || !metadata.is_dir()
        || metadata.uid() != current_uid()
        || required_mode.is_some_and(|mode| metadata.mode() & 0o777 != mode)
    {
        return Err(FILE_ERROR);
    }
    Ok(true)
}

fn check_file(metadata: &Metadata) -> Result<(), &'static str> {
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_file()
        || metadata.uid() != current_uid()
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(FILE_ERROR);
    }
    Ok(())
}

fn credentials_dir_for_read() -> Result<Option<PathBuf>, &'static str> {
    let home = env::home_dir().ok_or(FILE_ERROR)?;
    let config = home.join(".config");
    if !check_dir(&config, None)? {
        return Ok(None);
    }
    let dir = config.join("agentusage");
    if !check_dir(&dir, Some(0o700))? {
        return Ok(None);
    }
    Ok(Some(dir))
}

fn ensure_dir(path: &Path, mode: u32, require_exact: bool) -> Result<(), &'static str> {
    let required = require_exact.then_some(mode);
    if check_dir(path, required)? {
        return Ok(());
    }
    match fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            fs::set_permissions(path, Permissions::from_mode(mode)).map_err(|_| FILE_ERROR)?;
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return Err(FILE_ERROR),
    }
    if !check_dir(path, required)? {
        return Err(FILE_ERROR);
    }
    Ok(())
}

fn credentials_dir_for_write() -> Result<PathBuf, &'static str> {
    let home = env::home_dir().ok_or(FILE_ERROR)?;
    let config = home.join(".config");
    ensure_dir(&config, 0o700, false)?;
    let dir = config.join("agentusage");
    ensure_dir(&dir, 0o700, true)?;
    Ok(dir)
}

fn read_file_key() -> Result<Option<String>, &'static str> {
    let Some(dir) = credentials_dir_for_read()? else {
        return Ok(None);
    };
    let path = dir.join("credentials.json");
    let Some(metadata) = path_metadata(&path)? else {
        return Ok(None);
    };
    check_file(&metadata)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|_| FILE_ERROR)?;
    let opened = file.metadata().map_err(|_| FILE_ERROR)?;
    check_file(&opened)?;
    if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
        return Err(FILE_ERROR);
    }
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FILE_ERROR)?;
    if bytes.len() as u64 > MAX_CREDENTIAL_BYTES {
        return Err(FILE_ERROR);
    }
    let stored: StoredCredential = serde_json::from_slice(&bytes).map_err(|_| FILE_ERROR)?;
    if !valid_token(&stored.api_key) {
        return Err(FILE_ERROR);
    }
    Ok(Some(stored.api_key))
}

fn create_temp_file(dir: &Path) -> Result<(PathBuf, File), &'static str> {
    for _ in 0..32 {
        let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            ".credentials.json.tmp-{}-{sequence}",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(FILE_ERROR),
        }
    }
    Err(FILE_ERROR)
}

fn write_file_key(key: &str) -> Result<(), &'static str> {
    let dir = credentials_dir_for_write()?;
    let path = dir.join("credentials.json");
    if let Some(metadata) = path_metadata(&path)? {
        check_file(&metadata)?;
    }
    let data = serde_json::to_vec(&StoredCredential {
        api_key: key.to_owned(),
    })
    .map_err(|_| FILE_ERROR)?;
    let (temp_path, mut file) = create_temp_file(&dir)?;
    let result = (|| -> Result<(), &'static str> {
        file.set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| FILE_ERROR)?;
        file.write_all(&data).map_err(|_| FILE_ERROR)?;
        file.sync_all().map_err(|_| FILE_ERROR)?;
        drop(file);
        if let Some(metadata) = path_metadata(&path)? {
            check_file(&metadata)?;
        }
        fs::rename(&temp_path, &path).map_err(|_| FILE_ERROR)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
        return Err(FILE_ERROR);
    }
    if let Ok(directory) = File::open(&dir) {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn remove_file_key() -> Result<bool, &'static str> {
    let Some(dir) = credentials_dir_for_read()? else {
        return Ok(false);
    };
    let path = dir.join("credentials.json");
    let Some(metadata) = path_metadata(&path)? else {
        return Ok(false);
    };
    check_file(&metadata)?;
    fs::remove_file(&path).map_err(|_| FILE_ERROR)?;
    Ok(true)
}

pub(super) fn usage_key() -> Result<Option<String>, &'static str> {
    if let Some(value) = env::var_os("OPENCODE_USAGE_KEY") {
        return Ok(value.into_string().ok());
    }
    if let Ok(Some(key)) = stored_key() {
        return Ok(Some(key));
    }
    read_file_key().map_err(|_| "credential_storage_error")
}

pub(crate) fn show() -> Result<(), &'static str> {
    let status = if env::var_os("OPENCODE_USAGE_KEY").is_some() {
        "OPENCODE_USAGE_KEY (overrides stored credentials)"
    } else {
        let secret = stored_key();
        if matches!(secret, Ok(Some(_))) {
            "Secret Service"
        } else {
            match read_file_key() {
                Ok(Some(_)) => {
                    "credentials file ~/.config/agentusage/credentials.json (not encrypted at rest)"
                }
                Err(_) => "no key (credentials file failed security checks)",
                Ok(None) if secret.is_err() => "no key (Secret Service unavailable or locked)",
                Ok(None) => "no key (not configured)",
            }
        }
    };
    println!("OpenCode history uses {status}. Permissions are checked on use.");
    Ok(())
}

pub(crate) fn disconnect() -> Result<(), &'static str> {
    let secret = secret_tool("clear", None);
    let file_removed = remove_file_key().map_err(|_| FILE_REMOVE_ERROR)?;
    if secret.is_err() && !file_removed {
        return Err(
            "Could not remove the AgentUsage stored key. Secret Service is unavailable or locked and no credentials file entry was removed.",
        );
    }
    if secret.is_ok() {
        println!("Removed the AgentUsage OpenCode keyring entry. The provider key remains valid.");
    }
    if file_removed {
        println!(
            "Removed the AgentUsage OpenCode credentials file entry. The provider key remains valid."
        );
    }
    if secret.is_err() && file_removed {
        println!(
            "Secret Service was unavailable or locked; any keyring entry could not be removed."
        );
    }
    if env::var_os("OPENCODE_USAGE_KEY").is_some() {
        println!("Unset OPENCODE_USAGE_KEY to stop using the environment key.");
    }
    Ok(())
}

pub(crate) fn setup() -> Result<(), &'static str> {
    eprintln!(
        "Open https://opencode.ai/console\nAccount → Personal API keys → Add API key\nPermissions: Custom\nUsage: Read\nAll other permissions: None\nWorkspace usage export requires an owner or administrator."
    );
    let key = prompt()?;
    if !valid_token(&key) || verify(&CurlClient, &key).is_err() {
        return Err("Could not verify an active key with only Usage: Read. No key was saved.");
    }
    if secret_tool("store", Some(&key)).is_ok() {
        println!("Saved the OpenCode usage key in Secret Service.");
    } else {
        eprintln!("Secret Service is unavailable or locked.");
        eprintln!("AgentUsage can save the key in ~/.config/agentusage/credentials.json instead.");
        eprintln!(
            "File storage is not encrypted at rest; anyone who can read your files can read the key."
        );
        if !confirm("Save the key in the credentials file? [y/N]: ")? {
            return Err(
                "No key was saved. Secret Service is unavailable or locked and file storage was declined.",
            );
        }
        write_file_key(&key).map_err(|_| FILE_WRITE_ERROR)?;
        println!(
            "Saved the OpenCode usage key in ~/.config/agentusage/credentials.json (not encrypted at rest)."
        );
    }
    if env::var_os("OPENCODE_USAGE_KEY").is_some() {
        println!("Unset OPENCODE_USAGE_KEY to use the saved key.");
    }
    Ok(())
}

fn confirm(prompt: &str) -> Result<bool, &'static str> {
    let mut input = io::stdin().lock();
    let mut output = io::stderr().lock();
    if !input.is_terminal() || !output.is_terminal() {
        return Ok(false);
    }
    write!(output, "{prompt}")
        .and_then(|_| output.flush())
        .map_err(|_| INPUT_ERROR)?;
    let mut answer = String::new();
    loop {
        let mut byte = [0];
        if input.read_exact(&mut byte).is_err() {
            return Ok(false);
        }
        match byte[0] {
            b'\r' | b'\n' => break,
            8 | 127 => {
                answer.pop();
            }
            b @ b' '..=b'~' if answer.len() < 16 => answer.push(char::from(b)),
            _ => return Ok(false),
        }
    }
    Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
}

fn prompt() -> Result<String, &'static str> {
    let mut input = io::stdin().lock();
    let mut output = io::stderr().lock();
    if !input.is_terminal() || !output.is_terminal() {
        return Err(INPUT_ERROR);
    }
    let fd = input.as_raw_fd();
    let mut original = std::mem::MaybeUninit::uninit();
    // SAFETY: stdin stays locked and tcgetattr initializes the struct on success.
    if unsafe { libc::tcgetattr(fd, original.as_mut_ptr()) } != 0 {
        return Err(INPUT_ERROR);
    }
    let original = unsafe { original.assume_init() };
    let mut hidden = original;
    hidden.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
    hidden.c_cc[libc::VMIN] = 1;
    hidden.c_cc[libc::VTIME] = 0;
    // SAFETY: both settings are derived from this open terminal.
    let set = |settings: &libc::termios| unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, settings) };
    if set(&hidden) != 0 {
        return Err(INPUT_ERROR);
    }
    let result = (|| {
        write!(output, "API key (hidden): ").map_err(|_| INPUT_ERROR)?;
        let mut key = String::with_capacity(4096);
        loop {
            let mut byte = [0];
            input.read_exact(&mut byte).map_err(|_| INPUT_ERROR)?;
            match byte[0] {
                b'\r' | b'\n' => return Ok(key),
                8 | 127 => {
                    key.pop();
                }
                b @ b'!'..=b'~' if key.len() < 4096 => key.push(char::from(b)),
                _ => return Err("Key entry cancelled or invalid."),
            }
        }
    })();
    if set(&original) != 0 {
        return Err("Could not restore the terminal. Run stty sane.");
    }
    eprintln!();
    result
}
