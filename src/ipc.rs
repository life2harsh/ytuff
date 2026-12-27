//! Local transport for the daemon: a per-user Unix domain socket (Linux/macOS) or a
//! per-user named pipe (Windows), plus the token handshake and line framing.
//!
//! The wire protocol on top of this is described in `DAEMON_PROTOCOL.md`.

use anyhow::{anyhow, bail, Context, Result};
use interprocess::local_socket::{
    prelude::*, ConnectOptions, Listener, ListenerNonblockingMode, ListenerOptions, Stream,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Bumped when the framing or handshake changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 2;

/// Upper bound for one frame; a longer line is treated as a protocol error.
const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// First frame a client sends on every connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    pub token: String,
}

/// The daemon's answer to [`Hello`]. On `ok: false` the daemon closes the connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelloReply {
    pub ok: bool,
    pub version: u32,
    pub message: String,
}

/// A stream that one thread can read while another writes (`&Stream` is `Read + Write`).
/// The connection closes when the last clone is dropped.
#[derive(Clone)]
pub struct SharedStream(Arc<Stream>);

impl SharedStream {
    pub fn new(stream: Stream) -> Self {
        Self(Arc::new(stream))
    }
}

impl Read for SharedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for SharedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

/// An authenticated connection: a buffered reader and a writer over the same stream.
pub struct Connection {
    pub reader: BufReader<SharedStream>,
    pub writer: SharedStream,
}

/// Where this user's daemon listens and where its token lives.
#[derive(Clone, Debug)]
pub struct Endpoint {
    #[cfg(unix)]
    pub socket: PathBuf,
    #[cfg(windows)]
    pub pipe: String,
    pub token_file: PathBuf,
}

impl Endpoint {
    /// The endpoint for the current user.
    ///
    /// - Unix: `$XDG_RUNTIME_DIR/ytuff/daemon.sock`, or `/tmp/ytuff-<uid>/daemon.sock` on
    ///   Linux without `XDG_RUNTIME_DIR` (the per-user temp dir elsewhere). The directory is
    ///   created `0700` and must be owned by us; the token sits next to the socket.
    /// - Windows: `\\.\pipe\ytuff-daemon-<user SID>`, token in the user's local app data.
    pub fn current() -> Result<Self> {
        #[cfg(unix)]
        {
            let dir = unix::runtime_dir();
            Ok(Self {
                socket: dir.join("daemon.sock"),
                token_file: dir.join("daemon.token"),
            })
        }
        #[cfg(windows)]
        {
            let paths = crate::appdata::AppPaths::discover();
            Ok(Self {
                pipe: format!("ytuff-daemon-{}", windows::current_user_sid()?),
                token_file: paths.data_dir.join("daemon.token"),
            })
        }
    }

    /// Human-readable location, for error messages and `ytuff status`.
    pub fn describe(&self) -> String {
        #[cfg(unix)]
        {
            self.socket.display().to_string()
        }
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\{}", self.pipe)
        }
    }

    /// Creates the listener with owner-only access. Fails if another daemon already
    /// answers on this endpoint; a stale socket file from a crashed daemon is removed.
    pub fn listen(&self) -> Result<Listener> {
        #[cfg(unix)]
        {
            unix::listen(self)
        }
        #[cfg(windows)]
        {
            windows::listen(self)
        }
    }

    /// Opens a raw connection (no handshake).
    pub fn connect_raw(&self) -> Result<Stream> {
        #[cfg(unix)]
        let name = {
            use interprocess::local_socket::GenericFilePath;
            self.socket.as_os_str().to_fs_name::<GenericFilePath>()?
        };
        #[cfg(windows)]
        let name = {
            use interprocess::local_socket::GenericNamespaced;
            self.pipe.as_str().to_ns_name::<GenericNamespaced>()?
        };
        ConnectOptions::new()
            .name(name)
            .wait_mode(interprocess::ConnectWaitMode::Timeout(CONNECT_TIMEOUT))
            .connect_sync()
            .with_context(|| format!("Could not connect to the daemon at {}", self.describe()))
    }

    /// Connects and authenticates. Returns the two halves, ready for request frames.
    pub fn connect(&self) -> Result<Connection> {
        let token = read_token(&self.token_file)?;
        let mut writer = SharedStream::new(self.connect_raw()?);
        let recv = writer.clone();
        write_frame(
            &mut writer,
            &Hello {
                version: PROTOCOL_VERSION,
                token,
            },
        )?;
        let mut reader = BufReader::new(recv);
        let reply: HelloReply = read_frame(&mut reader)?
            .ok_or_else(|| anyhow!("Daemon closed the connection during the handshake"))?;
        if !reply.ok {
            bail!("Daemon refused the connection: {}", reply.message);
        }
        if reply.version != PROTOCOL_VERSION {
            bail!(
                "Daemon speaks protocol v{}, this client v{}; restart the daemon",
                reply.version,
                PROTOCOL_VERSION
            );
        }
        Ok(Connection { reader, writer })
    }

    /// Checks a connecting peer before the handshake. On Unix the peer must run as our
    /// user (defence in depth on top of the socket's `0600` mode).
    pub fn check_peer(&self, _stream: &Stream) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let creds = _stream
                .peer_creds()
                .context("Could not read peer credentials")?;
            let ours = unsafe { libc::geteuid() };
            match creds.euid() {
                Some(uid) if uid == ours => {}
                Some(uid) => bail!("peer runs as uid {uid}, daemon as {ours}"),
                None => bail!("peer credentials carry no uid"),
            }
        }
        Ok(())
    }
}

/// Generates a fresh random token and stores it readable only by us.
pub fn write_new_token(path: &Path) -> Result<String> {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    let _ = fs::remove_file(path);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("Could not create {}", path.display()))?;
    file.write_all(token.as_bytes())?;
    Ok(token)
}

pub fn read_token(path: &Path) -> Result<String> {
    let token = fs::read_to_string(path)
        .with_context(|| format!("Could not read the daemon token at {}", path.display()))?;
    Ok(token.trim().to_string())
}

/// Constant-time comparison, so a wrong token can't be guessed byte by byte from timing.
pub fn tokens_match(expected: &str, given: &str) -> bool {
    let (a, b) = (expected.as_bytes(), given.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Writes one newline-terminated JSON frame.
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()?;
    Ok(())
}

/// Reads one frame. `Ok(None)` means the peer closed the connection cleanly.
pub fn read_frame<R: BufRead, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>> {
    let mut line = String::new();
    let read = reader.by_ref().take(MAX_FRAME_BYTES).read_line(&mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') && read as u64 >= MAX_FRAME_BYTES {
        bail!("frame larger than {MAX_FRAME_BYTES} bytes");
    }
    if line.trim().is_empty() {
        bail!("empty frame");
    }
    Ok(Some(serde_json::from_str(&line)?))
}

#[cfg(unix)]
mod unix {
    use super::*;
    use interprocess::local_socket::GenericFilePath;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    pub fn runtime_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let dir = PathBuf::from(dir);
            if dir.is_dir() {
                return dir.join("ytuff");
            }
        }
        #[cfg(target_os = "linux")]
        {
            PathBuf::from(format!("/tmp/ytuff-{}", unsafe { libc::geteuid() }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            // macOS and the BSDs already give every user a private $TMPDIR
            std::env::temp_dir().join("ytuff")
        }
    }

    /// Creates `dir` as `0700`, refusing a directory (or symlink) someone else planted.
    pub fn ensure_private_dir(dir: &Path) -> Result<()> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if !meta.is_dir() {
                    bail!("{} exists and is not a directory", dir.display());
                }
                #[cfg(target_os = "linux")]
                {
                    let ours = unsafe { libc::geteuid() };
                    if meta.uid() != ours {
                        bail!(
                            "{} is owned by uid {}, not by us ({ours})",
                            dir.display(),
                            meta.uid()
                        );
                    }
                }
                let _ = meta.uid();
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(dir)
                    .with_context(|| format!("Could not create {}", dir.display()))?;
            }
            Err(err) => return Err(err.into()),
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("Could not restrict {}", dir.display()))?;
        Ok(())
    }

    pub fn listen(endpoint: &Endpoint) -> Result<Listener> {
        let dir = endpoint
            .socket
            .parent()
            .ok_or_else(|| anyhow!("socket path has no parent"))?;
        ensure_private_dir(dir)?;

        if endpoint.socket.exists() {
            if endpoint.connect_raw().is_ok() {
                bail!("A daemon is already running at {}", endpoint.describe());
            }
            fs::remove_file(&endpoint.socket).with_context(|| {
                format!(
                    "Could not remove stale socket {}",
                    endpoint.socket.display()
                )
            })?;
        }

        let name = endpoint
            .socket
            .as_os_str()
            .to_fs_name::<GenericFilePath>()?;
        #[allow(unused_mut)]
        let mut options = ListenerOptions::new()
            .name(name)
            .nonblocking(ListenerNonblockingMode::Accept)
            .reclaim_name(true);
        #[cfg(target_os = "linux")]
        {
            use interprocess::os::unix::local_socket::ListenerOptionsExt;
            options = options.mode(0o600);
        }
        let listener = options
            .create_sync()
            .with_context(|| format!("Could not listen on {}", endpoint.describe()))?;
        // also covers platforms where the pre-bind mode isn't supported
        fs::set_permissions(&endpoint.socket, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Could not restrict {}", endpoint.socket.display()))?;
        Ok(listener)
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use interprocess::local_socket::GenericNamespaced;
    use interprocess::os::windows::local_socket::ListenerOptionsExt;
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;
    use widestring::U16CString;

    pub fn listen(endpoint: &Endpoint) -> Result<Listener> {
        // owner-only DACL: only this user's SID may open the pipe (no Everyone read access)
        let sddl = U16CString::from_str(format!("D:P(A;;GA;;;{})", current_user_sid()?))?;
        let name = endpoint.pipe.as_str().to_ns_name::<GenericNamespaced>()?;
        // A pipe name lives until every instance is closed, so a daemon that is still
        // exiting can hold it for a moment after it stopped answering. Wait that out, but
        // give up straight away if a daemon actually answers.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let attempt = ListenerOptions::new()
                .name(name.borrow())
                .nonblocking(ListenerNonblockingMode::Accept)
                .security_descriptor(
                    SecurityDescriptor::deserialize(&sddl)
                        .context("Could not build the pipe's security descriptor")?,
                )
                .create_sync();
            match attempt {
                Ok(listener) => return Ok(listener),
                Err(err) => {
                    if endpoint.connect_raw().is_ok() {
                        bail!("A daemon is already running at {}", endpoint.describe());
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(err).with_context(|| {
                            format!("Could not listen on {}", endpoint.describe())
                        });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    /// The current user's SID as a string, e.g. `S-1-5-21-…-1001`.
    pub fn current_user_sid() -> Result<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
        use windows_sys::Win32::Security::{
            GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!(
                    "OpenProcessToken failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
            // u64 storage keeps TOKEN_USER suitably aligned
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
            CloseHandle(token);
            if ok == 0 {
                bail!(
                    "GetTokenInformation failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut wide: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut wide) == 0 {
                bail!(
                    "ConvertSidToStringSidW failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            let mut n = 0;
            while *wide.add(n) != 0 {
                n += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
            LocalFree(wide.cast());
            Ok(sid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_eof_is_none() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &Hello {
                version: 2,
                token: "t".into(),
            },
        )
        .unwrap();
        write_frame(
            &mut buf,
            &Hello {
                version: 3,
                token: "u".into(),
            },
        )
        .unwrap();
        let mut reader = BufReader::new(&buf[..]);
        let a: Hello = read_frame(&mut reader).unwrap().unwrap();
        let b: Hello = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!((a.version, a.token.as_str()), (2, "t"));
        assert_eq!((b.version, b.token.as_str()), (3, "u"));
        assert!(read_frame::<_, Hello>(&mut reader).unwrap().is_none());
    }

    #[test]
    fn garbage_frame_is_an_error() {
        let mut reader = BufReader::new(&b"not json\n"[..]);
        assert!(read_frame::<_, Hello>(&mut reader).is_err());
    }

    #[test]
    fn token_comparison() {
        assert!(tokens_match("abc123", "abc123"));
        assert!(!tokens_match("abc123", "abc124"));
        assert!(!tokens_match("abc123", "abc12"));
        assert!(!tokens_match("abc123", ""));
    }

    #[test]
    fn token_file_is_fresh_and_private() {
        let dir = std::env::temp_dir().join(format!("ytuff-token-test-{}", std::process::id()));
        let path = dir.join("daemon.token");
        let first = write_new_token(&path).unwrap();
        let second = write_new_token(&path).unwrap();
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        assert_eq!(read_token(&path).unwrap(), second);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
