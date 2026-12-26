use rand::{rngs::OsRng, RngCore};
use std::{
    collections::HashSet,
    io::{self, Read, Seek, Write},
    net::Ipv6Addr,
    path::Path,
    process::{ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type BackupResult<T> = std::result::Result<T, &'static str>;

const INVALID_KIND: &str = "BACKUP_KIND";
const INVALID_LOCATION: &str = "BACKUP_LOCATION";
const INVALID_FILES: &str = "BACKUP_FILES";
const UNSAFE_PATH: &str = "BACKUP_UNSAFE_PATH";
const IO_FAILED: &str = "BACKUP_IO";
const COMMIT_UNCERTAIN: &str = "BACKUP_COMMIT_UNCERTAIN";
const SSH_FAILED: &str = "BACKUP_SSH";
const SSH_TIMEOUT: &str = "BACKUP_SSH_TIMEOUT";
const SSH_LIMIT: Duration = Duration::from_secs(120);

pub(super) fn validate(kind: &str, location: &str) -> BackupResult<()> {
    match kind {
        "local" => local::validate(local_path(location)?),
        "ssh" => ssh_target(location).map(|_| ()),
        _ => Err(INVALID_KIND),
    }
}

pub(super) fn write_backup(
    kind: &str,
    location: &str,
    files: &[(String, Vec<u8>)],
) -> BackupResult<()> {
    validate_files(files)?;
    match kind {
        "local" => local::write(local_path(location)?, &snapshot_name()?, files),
        "ssh" => {
            let target = ssh_target(location)?;
            let snapshot = snapshot_name()?;
            let stream = ssh_stream(&target.path, &snapshot, files).map_err(|_| IO_FAILED)?;
            run_ssh(
                &mut ssh_command(&target),
                Stdio::from(stream),
                &snapshot,
                SSH_LIMIT,
            )
        }
        _ => Err(INVALID_KIND),
    }
}

fn snapshot_name() -> BackupResult<String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| IO_FAILED)?
        .as_millis();
    let mut nonce = [0; 16];
    OsRng.try_fill_bytes(&mut nonce).map_err(|_| IO_FAILED)?;
    Ok(format!(
        "backup-{millis:013}-{:032x}",
        u128::from_be_bytes(nonce)
    ))
}

fn windows_device_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn validate_files(files: &[(String, Vec<u8>)]) -> BackupResult<()> {
    let mut names = HashSet::with_capacity(files.len());
    if files.is_empty() {
        return Err(INVALID_FILES);
    }
    for (name, _) in files {
        if name.len() > 255
            || name.strip_suffix(".json").is_none_or(str::is_empty)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            || windows_device_name(name)
            || !names.insert(name.to_ascii_lowercase())
        {
            return Err(INVALID_FILES);
        }
    }
    Ok(())
}

fn local_path(location: &str) -> BackupResult<&Path> {
    #[cfg(windows)]
    let location = if location.is_empty() {
        r"D:\@aiconfig"
    } else {
        location
    };

    let path = Path::new(location);
    if !path.is_absolute() || location.chars().any(char::is_control) {
        return Err(INVALID_LOCATION);
    }

    #[cfg(unix)]
    let parts = location[1..].trim_end_matches('/').split('/');
    #[cfg(windows)]
    let parts = {
        use std::path::{Component, Prefix};
        if !matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err(INVALID_LOCATION);
        }
        let drive_path = location.strip_prefix(r"\\?\").unwrap_or(location);
        if drive_path.len() != location.len() && drive_path.contains('/') {
            return Err(INVALID_LOCATION);
        }
        drive_path[3..]
            .trim_end_matches(['/', '\\'])
            .split(['/', '\\'])
    };

    for part in parts {
        if matches!(part, "" | "." | "..") {
            return Err(INVALID_LOCATION);
        }
        #[cfg(windows)]
        if part.ends_with(['.', ' '])
            || part.contains([':', '<', '>', '"', '|', '?', '*'])
            || windows_device_name(part)
        {
            return Err(INVALID_LOCATION);
        }
    }
    Ok(path)
}

struct SshTarget<'a> {
    host: &'a str,
    user: Option<&'a str>,
    port: u16,
    path: Vec<u8>,
}

fn ssh_target(location: &str) -> BackupResult<SshTarget<'_>> {
    if location.len() > 4096
        || location
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || location.contains(['?', '#', '\\'])
    {
        return Err(INVALID_LOCATION);
    }
    let (authority, path) = location
        .strip_prefix("ssh://")
        .and_then(|address| address.split_once('/'))
        .ok_or(INVALID_LOCATION)?;
    let (user, address) = match authority.split_once('@') {
        Some((user, address))
            if !user.is_empty()
                && !user.starts_with('-')
                && user
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)) =>
        {
            (Some(user), address)
        }
        Some(_) => return Err(INVALID_LOCATION),
        None => (None, authority),
    };

    let (host, port) = if let Some(ipv6) = address.strip_prefix('[') {
        let (host, suffix) = ipv6.split_once(']').ok_or(INVALID_LOCATION)?;
        host.parse::<Ipv6Addr>().map_err(|_| INVALID_LOCATION)?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or(INVALID_LOCATION)?)
        };
        (host, port)
    } else {
        let (host, port) = address
            .split_once(':')
            .map_or((address, None), |(host, port)| (host, Some(port)));
        if host.len() > 253
            || host
                .strip_suffix('.')
                .unwrap_or(host)
                .split('.')
                .any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                })
        {
            return Err(INVALID_LOCATION);
        }
        (host, port)
    };
    let port = match port {
        Some(port) if port.bytes().all(|byte| byte.is_ascii_digit()) => port
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .ok_or(INVALID_LOCATION)?,
        Some(_) => return Err(INVALID_LOCATION),
        None => 22,
    };

    let mut decoded_path = vec![b'/'];
    for part in path.strip_suffix('/').unwrap_or(path).split('/') {
        let start = decoded_path.len();
        let mut bytes = part.bytes();
        while let Some(byte) = bytes.next() {
            let byte = if byte == b'%' {
                let high = bytes
                    .next()
                    .and_then(|digit| (digit as char).to_digit(16))
                    .ok_or(INVALID_LOCATION)?;
                let low = bytes
                    .next()
                    .and_then(|digit| (digit as char).to_digit(16))
                    .ok_or(INVALID_LOCATION)?;
                (high * 16 + low) as u8
            } else {
                byte
            };
            if byte.is_ascii_control() || b"/\\".contains(&byte) {
                return Err(INVALID_LOCATION);
            }
            decoded_path.push(byte);
        }
        if matches!(&decoded_path[start..], b"" | b"." | b"..") {
            return Err(INVALID_LOCATION);
        }
        decoded_path.push(b'/');
    }
    decoded_path.pop();

    Ok(SshTarget {
        host,
        user,
        port,
        path: decoded_path,
    })
}

fn ssh_command(target: &SshTarget<'_>) -> Command {
    let mut command = Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .args([
            "-F",
            "none",
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "PreferredAuthentications=publickey",
            "-o",
            "PasswordAuthentication=no",
            "-o",
            "KbdInteractiveAuthentication=no",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ConnectionAttempts=1",
            "-p",
        ])
        .arg(target.port.to_string())
        .env("SSH_ASKPASS_REQUIRE", "never");
    if let Some(user) = target.user {
        command.args(["-l", user]);
    }
    // OpenSSH sends the final argument through the remote login shell. Quote
    // only the fixed program. All connection-specific path and file data use stdin.
    command.args(["--", target.host]).arg(format!(
        "python3 -I -c '{}'",
        REMOTE_WRITER.replace('\'', "'\"'\"'")
    ));
    command
}

fn ssh_stream(
    path: &[u8],
    snapshot: &str,
    files: &[(String, Vec<u8>)],
) -> io::Result<std::fs::File> {
    let mut stream = tempfile::tempfile()?;
    stream.write_all(path)?;
    writeln!(stream, "\n{snapshot}")?;
    for (name, ciphertext) in files {
        writeln!(stream, "{} {name}", ciphertext.len())?;
        stream.write_all(ciphertext)?;
    }
    stream.write_all(b"\n")?;
    stream.rewind()?;
    Ok(stream)
}

fn run_ssh(
    command: &mut Command,
    input: Stdio,
    snapshot: &str,
    timeout: Duration,
) -> BackupResult<()> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| SSH_FAILED)?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let result = (|| {
        let mut receipt = [0; 128];
        let mut length = 0;
        let mut eof = false;
        loop {
            let status = child.try_wait().map_err(|_| SSH_FAILED)?;
            if let Some(status) = status {
                match status.code() {
                    Some(0) => (),
                    Some(73) => return Err(UNSAFE_PATH),
                    Some(74) => return Err(IO_FAILED),
                    Some(75) => return Err(COMMIT_UNCERTAIN),
                    _ => return Err(SSH_FAILED),
                }
            }
            if !eof {
                match read_ready(&mut stdout, &mut receipt[length..]) {
                    Ok(0) => eof = true,
                    Ok(bytes) => {
                        length += bytes;
                        if length == receipt.len() || length > snapshot.len() + 1 {
                            return Err(SSH_FAILED);
                        }
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(_) => return Err(SSH_FAILED),
                }
            }
            if status.is_some() && eof {
                return (receipt[..length].strip_suffix(b"\n") == Some(snapshot.as_bytes()))
                    .then_some(())
                    .ok_or(SSH_FAILED);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SSH_TIMEOUT);
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    })();
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = thread::Builder::new().spawn(move || child.wait());
    }
    result
}

// A child helper can inherit stdout. Read only available bytes and enforce the
// same deadline for the receipt and process exit.
#[cfg(unix)]
fn read_ready(stdout: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
    use std::os::fd::AsRawFd;

    let mut ready = libc::pollfd {
        fd: stdout.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    match unsafe { libc::poll(&mut ready, 1, 0) } {
        1 => stdout.read(buffer),
        0 => Err(io::ErrorKind::WouldBlock.into()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(windows)]
fn read_ready(stdout: &mut ChildStdout, buffer: &mut [u8]) -> io::Result<usize> {
    use std::{ffi::c_void, os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            pipe: *mut c_void,
            buffer: *mut c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            remaining: *mut u32,
        ) -> i32;
    }

    let mut available = 0;
    if unsafe {
        PeekNamedPipe(
            stdout.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            return Ok(0);
        }
        return Err(error);
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let count = buffer.len().min(available as usize);
    stdout.read(&mut buffer[..count])
}

// Directory file descriptors prevent ancestor links from redirecting writes
// during traversal, staging, or publication. A receipt follows durable publication.
const REMOTE_WRITER: &str = r#"
import ctypes, errno, os, re, sys

class UnsafePath(Exception):
    pass

directory_flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW

def open_directory(parent, name):
    try:
        try:
            return os.open(name, directory_flags, dir_fd=parent)
        except FileNotFoundError:
            try:
                os.mkdir(name, 0o700, dir_fd=parent)
            except FileExistsError:
                pass
            else:
                os.fsync(parent)
            return os.open(name, directory_flags, dir_fd=parent)
    except OSError as error:
        if error.errno in (errno.ELOOP, errno.ENOTDIR):
            raise UnsafePath from None
        raise

def publish(parent, stage, snapshot):
    libc = ctypes.CDLL(None, use_errno=True)
    if sys.platform == 'darwin':
        rename = getattr(libc, 'renameatx_np', None)
        flags = 4  # RENAME_EXCL
    else:
        rename = getattr(libc, 'renameat2', None)
        flags = 1  # RENAME_NOREPLACE
    if rename is None:
        raise OSError(errno.ENOTSUP, 'exclusive rename unavailable')
    rename.argtypes = (ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint)
    if rename(parent, stage, parent, snapshot, flags) != 0:
        error = ctypes.get_errno()
        if error in (errno.EEXIST, errno.ENOTEMPTY):
            raise UnsafePath
        raise OSError(error, os.strerror(error))

def write_backup():
    stream = sys.stdin.buffer
    path = stream.readline(4097)
    snapshot = stream.readline(128)
    if not path.startswith(b'/') or not path.endswith(b'\n'):
        raise ValueError
    parts = path[1:-1].split(b'/')
    if any(part in (b'', b'.', b'..') for part in parts):
        raise UnsafePath
    if not re.fullmatch(rb'backup-[0-9]{13,}-[a-f0-9]{32}\n', snapshot):
        raise ValueError
    snapshot = snapshot[:-1]

    parent = os.open(b'/', directory_flags)
    for part in parts:
        child = open_directory(parent, part)
        os.close(parent)
        parent = child

    stage = b'.stage-' + snapshot
    os.mkdir(stage, 0o700, dir_fd=parent)
    stage_fd = os.open(stage, directory_flags, dir_fd=parent)
    names = []
    try:
        while True:
            header = stream.readline(288)
            if header == b'\n':
                break
            record = re.fullmatch(rb'([0-9]{1,20}) ([A-Za-z0-9._-]{1,250}\.json)\n', header)
            if not record:
                raise ValueError
            length, name = record.groups()
            remaining = int(length)
            descriptor = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                                 0o600, dir_fd=stage_fd)
            names.append(name)
            with os.fdopen(descriptor, 'wb') as destination:
                while remaining:
                    block = stream.read(min(remaining, 65536))
                    if not block:
                        raise EOFError
                    destination.write(block)
                    remaining -= len(block)
                destination.flush()
                os.fsync(destination.fileno())
        if not names or stream.read(1):
            raise ValueError
        os.fsync(stage_fd)
        publish(parent, stage, snapshot)
    except BaseException:
        for name in names:
            os.unlink(name, dir_fd=stage_fd)
        os.rmdir(stage, dir_fd=parent)
        raise
    finally:
        os.close(stage_fd)

    try:
        os.fsync(parent)
        sys.stdout.buffer.write(snapshot + b'\n')
        sys.stdout.buffer.flush()
    except OSError:
        sys.exit(75)

try:
    write_backup()
except UnsafePath:
    sys.exit(73)
except (OSError, EOFError, ValueError):
    sys.exit(74)
"#;

#[cfg(unix)]
mod local {
    use super::{BackupResult, COMMIT_UNCERTAIN, IO_FAILED, UNSAFE_PATH};
    use std::{
        ffi::{CStr, CString},
        fs::File,
        io::{self, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::Path,
    };

    const DIRECTORY_FLAGS: libc::c_int =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    pub(super) fn validate(path: &Path) -> BackupResult<()> {
        walk(path, false).map(|_| ())
    }

    pub(super) fn write(
        path: &Path,
        snapshot: &str,
        files: &[(String, Vec<u8>)],
    ) -> BackupResult<()> {
        let directory = walk(path, true)?.ok_or(IO_FAILED)?;
        let stage_name = CString::new(format!(".stage-{snapshot}")).map_err(|_| IO_FAILED)?;
        let snapshot = CString::new(snapshot).map_err(|_| IO_FAILED)?;
        make_directory(&directory, &stage_name).map_err(|_| IO_FAILED)?;

        let result = (|| {
            let stage = open_at(&directory, &stage_name, DIRECTORY_FLAGS, 0).map_err(path_error)?;
            let result = (|| {
                for (name, ciphertext) in files {
                    let name = CString::new(name.as_str()).map_err(|_| IO_FAILED)?;
                    let mut file = open_at(
                        &stage,
                        &name,
                        libc::O_WRONLY
                            | libc::O_CREAT
                            | libc::O_EXCL
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC,
                        0o600,
                    )
                    .map_err(path_error)?;
                    file.write_all(ciphertext)
                        .and_then(|_| file.sync_all())
                        .map_err(|_| IO_FAILED)?;
                }
                stage.sync_all().map_err(|_| IO_FAILED)?;
                publish(directory.as_raw_fd(), &stage_name, &snapshot)
            })();
            if result.is_err() {
                for (name, _) in files {
                    if let Ok(name) = CString::new(name.as_str()) {
                        unsafe { libc::unlinkat(stage.as_raw_fd(), name.as_ptr(), 0) };
                    }
                }
            }
            result
        })();
        if result.is_err() {
            unsafe {
                libc::unlinkat(
                    directory.as_raw_fd(),
                    stage_name.as_ptr(),
                    libc::AT_REMOVEDIR,
                )
            };
        }
        result?;
        directory.sync_all().map_err(|_| COMMIT_UNCERTAIN)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn publish(parent: libc::c_int, stage: &CStr, snapshot: &CStr) -> BackupResult<()> {
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                parent,
                stage.as_ptr(),
                parent,
                snapshot.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                parent,
                stage.as_ptr(),
                parent,
                snapshot.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if result == 0 {
            return Ok(());
        }
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::EEXIST | libc::ENOTEMPTY) => Err(UNSAFE_PATH),
            _ => Err(IO_FAILED),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn publish(_: libc::c_int, _: &CStr, _: &CStr) -> BackupResult<()> {
        Err(IO_FAILED)
    }

    fn walk(path: &Path, create: bool) -> BackupResult<Option<File>> {
        let mut directory = File::open("/").map_err(|_| IO_FAILED)?;
        for name in path.iter().skip(1) {
            let name = CString::new(name.as_bytes()).map_err(|_| UNSAFE_PATH)?;
            directory = match open_at(&directory, &name, DIRECTORY_FLAGS, 0) {
                Ok(child) => child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    match make_directory(&directory, &name) {
                        Ok(()) => directory.sync_all().map_err(|_| IO_FAILED)?,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(error) => return Err(path_error(error)),
                    }
                    open_at(&directory, &name, DIRECTORY_FLAGS, 0).map_err(path_error)?
                }
                Err(error) => return Err(path_error(error)),
            };
        }
        Ok(Some(directory))
    }

    fn path_error(error: io::Error) -> &'static str {
        match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => UNSAFE_PATH,
            _ => IO_FAILED,
        }
    }

    fn make_directory(parent: &File, name: &CStr) -> io::Result<()> {
        match unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn open_at(
        parent: &File,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::c_uint,
    ) -> io::Result<File> {
        let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, mode) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }
}

#[cfg(windows)]
mod local {
    use super::{BackupResult, IO_FAILED, UNSAFE_PATH};
    use std::{
        fs::{self, File, OpenOptions},
        io::{self, Write},
        os::windows::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
        path::Path,
    };
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        MOVEFILE_WRITE_THROUGH,
    };

    pub(super) fn validate(path: &Path) -> BackupResult<()> {
        walk(path, false).map(|_| ())
    }

    pub(super) fn write(
        path: &Path,
        snapshot: &str,
        files: &[(String, Vec<u8>)],
    ) -> BackupResult<()> {
        let _directory_guards = walk(path, true)?;
        let stage = tempfile::Builder::new()
            .prefix(".stage-backup-")
            .tempdir_in(path)
            .map_err(|_| IO_FAILED)?;
        {
            let _stage_guard = pin_directory(stage.path())?;
            for (name, ciphertext) in files {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(stage.path().join(name))
                    .map_err(|_| IO_FAILED)?;
                file.write_all(ciphertext)
                    .and_then(|_| file.sync_all())
                    .map_err(|_| IO_FAILED)?;
            }
        }
        let directory = path.canonicalize().map_err(|_| IO_FAILED)?;
        let from: Vec<u16> = directory
            .join(stage.path().file_name().ok_or(IO_FAILED)?)
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        let destination = directory.join(snapshot);
        let to: Vec<u16> = destination
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect();
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
            return match io::Error::last_os_error()
                .raw_os_error()
                .map(|code| code as u32)
            {
                Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) => Err(UNSAFE_PATH),
                _ => Err(IO_FAILED),
            };
        }
        drop(stage.keep());
        Ok(())
    }

    fn walk(path: &Path, create: bool) -> BackupResult<Vec<File>> {
        let mut ancestors: Vec<_> = path
            .ancestors()
            .take_while(|path| path.is_absolute())
            .collect();
        let mut guards = Vec::with_capacity(ancestors.len());
        while let Some(ancestor) = ancestors.pop() {
            let directory = match open_directory(ancestor) {
                Ok(directory) => check_directory(directory)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        break;
                    }
                    match fs::create_dir(ancestor) {
                        Ok(()) => (),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                        Err(_) => return Err(IO_FAILED),
                    }
                    pin_directory(ancestor)?
                }
                Err(_) => return Err(IO_FAILED),
            };
            guards.push(directory);
        }
        Ok(guards)
    }

    fn pin_directory(path: &Path) -> BackupResult<File> {
        check_directory(open_directory(path).map_err(|_| IO_FAILED)?)
    }

    fn check_directory(directory: File) -> BackupResult<File> {
        let metadata = directory.metadata().map_err(|_| IO_FAILED)?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(UNSAFE_PATH);
        }
        Ok(directory)
    }

    fn open_directory(path: &Path) -> io::Result<File> {
        // Omit delete sharing to keep checked ancestors in place until publication.
        OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SNAPSHOT: &str = "backup-0000000000000-0123456789abcdef0123456789abcdef";

    fn files() -> Vec<(String, Vec<u8>)> {
        vec![
            ("one.json".into(), vec![0, 10, 255]),
            ("two.json".into(), vec![1, 13]),
        ]
    }

    #[test]
    fn local_publish_and_failed_publication_preserve_previous_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("new parent")
            .join("backup");
        let location = path.to_str().unwrap();
        assert_eq!(validate("local", location), Ok(()));
        assert!(!path.exists());

        let files = files();
        assert_eq!(write_backup("local", location, &files), Ok(()));
        let previous = fs::read_dir(&path).unwrap().next().unwrap().unwrap().path();
        assert!(previous
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("backup-"));
        for (name, ciphertext) in &files {
            assert_eq!(fs::read(previous.join(name)).unwrap(), *ciphertext);
        }

        assert_eq!(
            local::write(
                &path,
                previous.file_name().unwrap().to_str().unwrap(),
                &[("one.json".into(), vec![42])]
            ),
            Err(UNSAFE_PATH)
        );
        assert_eq!(fs::read(previous.join("one.json")).unwrap(), files[0].1);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        assert_eq!(write_backup("local", location, &files), Ok(()));
        assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
    }

    #[test]
    fn local_preserves_an_existing_empty_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap();
        let existing = path.join(SNAPSHOT);
        fs::create_dir(&existing).unwrap();

        assert_eq!(local::write(&path, SNAPSHOT, &files()), Err(UNSAFE_PATH));
        assert_eq!(fs::read_dir(existing).unwrap().count(), 0);
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    }

    #[test]
    fn local_paths_and_filenames_are_checked_before_creating_directories() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().canonicalize().unwrap().join("absent");
        let location = path.to_str().unwrap();
        for name in [
            "../bad.json",
            "sub/bad.json",
            "sub\\bad.json",
            "device:fork.json",
            "COM1.json",
            "name.JSON",
            ".json",
            "非.json",
        ] {
            assert_eq!(
                write_backup("local", location, &[(name.into(), vec![])]),
                Err(INVALID_FILES)
            );
        }
        assert_eq!(
            write_backup(
                "local",
                location,
                &[("ONE.json".into(), vec![]), ("one.json".into(), vec![])]
            ),
            Err(INVALID_FILES)
        );
        assert!(!path.exists());
        assert_eq!(validate("local", "relative/home"), Err(INVALID_LOCATION));
        let separator = std::path::MAIN_SEPARATOR;
        let traversal = format!("{location}{separator}..{separator}name");
        assert_eq!(validate("local", &traversal), Err(INVALID_LOCATION));
        assert_eq!(validate("git", location), Err(INVALID_KIND));
        fs::write(&path, []).unwrap();
        assert_eq!(validate("local", location), Err(UNSAFE_PATH));
    }

    #[cfg(windows)]
    #[test]
    fn windows_default_and_reparse_points() {
        assert_eq!(local_path("").unwrap(), Path::new(r"D:\@aiconfig"));
        for location in [
            r"C:\work\NUL.txt",
            r"C:\work\name.\backup",
            r"C:\work\name:stream",
            r"\\server\share\backup",
        ] {
            assert_eq!(local_path(location), Err(INVALID_LOCATION));
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let junction = root.join("link");
        let destination = root.join("elsewhere");
        fs::create_dir(&destination).unwrap();
        // Directory junctions can be created without the symlink privilege.
        let output = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/j"])
            .arg(junction.to_str().unwrap().trim_start_matches(r"\\?\"))
            .arg(destination.to_str().unwrap().trim_start_matches(r"\\?\"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            validate("local", junction.to_str().unwrap()),
            Err(UNSAFE_PATH)
        );
        assert_eq!(
            write_backup("local", junction.join("nested").to_str().unwrap(), &files()),
            Err(UNSAFE_PATH)
        );
        assert_eq!(fs::read_dir(destination).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn unix_refuses_directory_symlinks_and_uses_private_modes() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let link = root.join("link");
        let destination = root.join("elsewhere");
        fs::create_dir(&destination).unwrap();
        symlink(&destination, &link).unwrap();
        assert_eq!(validate("local", link.to_str().unwrap()), Err(UNSAFE_PATH));
        assert_eq!(
            write_backup("local", link.join("nested").to_str().unwrap(), &files()),
            Err(UNSAFE_PATH)
        );
        assert_eq!(fs::read_dir(destination).unwrap().count(), 0);

        let directory = root.join("private");
        local::write(&directory, SNAPSHOT, &files()).unwrap();
        for (path, mode) in [
            (directory.clone(), 0o700),
            (directory.join(SNAPSHOT), 0o700),
            (directory.join(SNAPSHOT).join("one.json"), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
    }

    #[test]
    fn ssh_parses_urls_and_keeps_path_and_payload_out_of_args() {
        let target = ssh_target("ssh://backup_user@[::1]:2201/one/two%20%3B%24%27/").unwrap();
        assert_eq!(
            (target.host, target.user, target.port),
            ("::1", Some("backup_user"), 2201)
        );
        assert_eq!(target.path, b"/one/two ;$'");
        let command = ssh_command(&target);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        for option in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "PreferredAuthentications=publickey",
            "PasswordAuthentication=no",
        ] {
            assert!(args.contains(&option));
        }
        assert!(!args.iter().any(|arg| arg.contains("/one/two")));
        assert_eq!(
            &args[args.len() - 7..args.len() - 1],
            &["-p", "2201", "-l", "backup_user", "--", "::1"]
        );
        for invalid in [
            "ssh://-F/path",
            "ssh://user:credential@example.invalid/path",
            "ssh://u@example.invalid:0/path",
            "ssh://host:65536/path",
            "ssh://host//path",
            "ssh://host/path/%2E%2E/file",
            "ssh://host/path%2fother",
            "ssh://host/path%0a",
            "ssh://host/path?query",
            "ssh://host/",
        ] {
            assert_eq!(validate("ssh", invalid), Err(INVALID_LOCATION));
        }
    }

    #[test]
    fn ssh_stream_preserves_binary_frames() {
        let mut stream = ssh_stream(b"/mock/target", SNAPSHOT, &files()).unwrap();
        let mut received = Vec::new();
        stream.read_to_end(&mut received).unwrap();
        let mut expected = format!("/mock/target\n{SNAPSHOT}\n3 one.json\n").into_bytes();
        expected.extend_from_slice(b"\x00\x0a\xff2 two.json\n\x01\x0d\n");
        assert_eq!(received, expected);
    }

    #[test]
    fn ssh_requires_the_exact_receipt_and_successful_exit() {
        let receipt = format!("{SNAPSHOT}\n");
        for (output, status, expected) in [
            (receipt.as_str(), "0", Ok(())),
            ("", "0", Err(SSH_FAILED)),
            (
                "backup-0000000000001-0123456789abcdef0123456789abcdef\n",
                "0",
                Err(SSH_FAILED),
            ),
            (SNAPSHOT, "0", Err(SSH_FAILED)),
            (&format!("{receipt}\n"), "0", Err(SSH_FAILED)),
            (&"x".repeat(4096), "0", Err(SSH_FAILED)),
            (receipt.as_str(), "255", Err(SSH_FAILED)),
            ("", "75", Err(COMMIT_UNCERTAIN)),
        ] {
            assert_eq!(
                run_ssh(
                    &mut mock_ssh(output, status),
                    Stdio::null(),
                    SNAPSHOT,
                    Duration::from_secs(5)
                ),
                expected,
                "exit {status}, {} bytes",
                output.len()
            );
        }
    }

    #[test]
    fn ssh_times_out_waiting_for_exit_and_receipt_end() {
        let receipt = format!("{SNAPSHOT}\n");
        assert_eq!(
            run_ssh(
                &mut mock_ssh(&receipt, "wait"),
                Stdio::null(),
                SNAPSHOT,
                Duration::from_millis(100)
            ),
            Err(SSH_TIMEOUT)
        );
        #[cfg(unix)]
        {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "printf '%s\\n' \"$1\"; sleep 3 &",
                "ssh-fixture",
                SNAPSHOT,
            ]);
            let started = Instant::now();
            assert_eq!(
                run_ssh(
                    &mut command,
                    Stdio::null(),
                    SNAPSHOT,
                    Duration::from_millis(100)
                ),
                Err(SSH_TIMEOUT)
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }

    fn mock_ssh(receipt: &str, status: &str) -> Command {
        #[cfg(unix)]
        let mut command = {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                r#"
                printf '%s' "$BACKUP_FIXTURE_RECEIPT"
                if [ "$BACKUP_FIXTURE_STATUS" = wait ]; then exec sleep 5; fi
                exit "$BACKUP_FIXTURE_STATUS"
            "#,
            ]);
            command
        };
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("powershell.exe");
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"
                $receiptBytes = [Text.Encoding]::ASCII.GetBytes([string]$env:BACKUP_FIXTURE_RECEIPT)
                [Console]::OpenStandardOutput().Write($receiptBytes, 0, $receiptBytes.Length)
                if ($env:BACKUP_FIXTURE_STATUS -eq 'wait') { Start-Sleep -Seconds 5 }
                exit ([int]$env:BACKUP_FIXTURE_STATUS)
            "#,
            ]);
            command
        };
        command
            .env("BACKUP_FIXTURE_RECEIPT", receipt)
            .env("BACKUP_FIXTURE_STATUS", status);
        command
    }

    #[cfg(unix)]
    #[test]
    fn remote_writer_publishes_complete_frames_and_rejects_truncation_and_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let destination = root.join("dir ' ; $ (space)");
        let target = ssh_target("ssh://example.invalid/unused").unwrap();
        let remote_command = ssh_command(&target);
        let mut writer = Command::new("sh");
        writer
            .arg("-c")
            .arg(remote_command.get_args().last().unwrap());
        let location = destination.to_str().unwrap().as_bytes();
        let stream = ssh_stream(location, SNAPSHOT, &files()).unwrap();
        assert_eq!(
            run_ssh(
                &mut writer,
                Stdio::from(stream),
                SNAPSHOT,
                Duration::from_secs(5)
            ),
            Ok(())
        );
        assert_eq!(
            fs::read(destination.join(SNAPSHOT).join("one.json")).unwrap(),
            files()[0].1
        );

        let next = snapshot_name().unwrap();
        let stream = ssh_stream(location, &next, &files()).unwrap();
        stream
            .set_len(stream.metadata().unwrap().len() - 2)
            .unwrap();
        assert_eq!(
            run_ssh(
                &mut writer,
                Stdio::from(stream),
                &next,
                Duration::from_secs(5)
            ),
            Err(IO_FAILED)
        );
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
        assert_eq!(
            fs::read(destination.join(SNAPSHOT).join("two.json")).unwrap(),
            files()[1].1
        );

        let link = root.join("link");
        symlink(&destination, &link).unwrap();
        let stream = ssh_stream(
            link.join("escape").to_str().unwrap().as_bytes(),
            &next,
            &files(),
        )
        .unwrap();
        assert_eq!(
            run_ssh(
                &mut writer,
                Stdio::from(stream),
                &next,
                Duration::from_secs(5)
            ),
            Err(UNSAFE_PATH)
        );
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);

        let existing = destination.join(&next);
        fs::create_dir(&existing).unwrap();
        let stream = ssh_stream(location, &next, &files()).unwrap();
        assert_eq!(
            run_ssh(
                &mut writer,
                Stdio::from(stream),
                &next,
                Duration::from_secs(5)
            ),
            Err(UNSAFE_PATH)
        );
        assert_eq!(fs::read_dir(existing).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&destination).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn remote_writer_withholds_receipt_and_preserves_publication_when_parent_sync_fails() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().canonicalize().unwrap();
        let stream = ssh_stream(path.to_str().unwrap().as_bytes(), SNAPSHOT, &files()).unwrap();
        let fail_parent_sync = r#"
import errno, os
sync = os.fsync
parent_inode = os.stat(os.environ['BACKUP_FIXTURE_PARENT']).st_ino
def fsync(descriptor):
    if os.fstat(descriptor).st_ino == parent_inode:
        raise OSError(errno.EIO, 'fixture')
    sync(descriptor)
os.fsync = fsync
"#;
        let output = Command::new("python3")
            .args(["-I", "-c", &format!("{fail_parent_sync}{REMOTE_WRITER}")])
            .env("BACKUP_FIXTURE_PARENT", &path)
            .stdin(Stdio::from(stream))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(75));
        assert!(output.stdout.is_empty());
        for (name, ciphertext) in files() {
            assert_eq!(
                fs::read(path.join(SNAPSHOT).join(name)).unwrap(),
                ciphertext
            );
        }
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    }
}
