//! Local transport for the daemon: a per-user Unix domain socket (Linux/macOS) or a
//! per-user named pipe (Windows), plus the token handshake and line framing.
//!
//! The wire protocol on top of this is described in `daemon_protocol.md`.

use anyhow::{anyhow, bail, Context, Result};
use fs2::FileExt;
use interprocess::local_socket::{prelude::*, Listener, ListenerOptions, Stream};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bumped when the framing or handshake changes incompatibly.
pub const PROTOCOL_VERSION: u32 = 2;

/// Upper bound for one frame; a longer line is treated as a protocol error.
const MAX_FRAME_BYTES: u64 = 16 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a new daemon waits for one that is still exiting.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// Nothing is listening on the endpoint. Any other connection error means something is
/// there but refused us or couldn't be used, which must not be mistaken for "stopped".
#[derive(Debug)]
pub struct NotRunning(String);

impl std::fmt::Display for NotRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "No daemon is running at {}", self.0)
    }
}

impl std::error::Error for NotRunning {}

pub fn is_not_running(err: &anyhow::Error) -> bool {
    err.downcast_ref::<NotRunning>().is_some()
}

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

/// The endpoint as held by a running daemon.
pub struct Claim {
    pub listener: Listener,
    pub token: String,
    /// Held until the daemon has given up the endpoint.
    pub lock: fs::File,
}

/// Where this user's daemon listens and where its token lives.
#[derive(Clone, Debug)]
pub struct Endpoint {
    #[cfg(unix)]
    pub socket: PathBuf,
    #[cfg(windows)]
    pub pipe: String,
    pub token_file: PathBuf,
    /// Locked for as long as a daemon runs, so only one can own the endpoint.
    pub lock_file: PathBuf,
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
                lock_file: dir.join("daemon.lock"),
            })
        }
        #[cfg(windows)]
        {
            let paths = crate::appdata::AppPaths::discover();
            Ok(Self {
                pipe: format!("ytuff-daemon-{}", windows::current_user_sid()?),
                token_file: paths.data_dir.join("daemon.token"),
                lock_file: paths.data_dir.join("daemon.lock"),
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

    /// Claims the endpoint for a daemon: takes the lock, publishes a fresh token, then
    /// starts listening with owner-only access. Fails if another daemon has it.
    ///
    /// The lock makes checking for, removing and replacing a stale socket one step; without
    /// it two daemons starting after a crash could both end up with "the" socket. The OS
    /// releases it if the daemon dies.
    pub fn claim(&self) -> Result<Claim> {
        self.prepare_dir()?;
        let lock = self.lock()?;
        let token = write_new_token(&self.token_file)?;
        #[cfg(unix)]
        let listener = unix::listen(self)?;
        #[cfg(windows)]
        let listener = windows::listen(self)?;
        Ok(Claim {
            listener,
            token,
            lock,
        })
    }

    /// Gives the endpoint up. The lock goes last: until then no new daemon can have
    /// published a token or socket of its own that we would be deleting.
    pub fn release(&self, lock: fs::File) {
        let _ = fs::remove_file(&self.token_file);
        #[cfg(unix)]
        let _ = fs::remove_file(&self.socket);
        drop(lock);
    }

    fn prepare_dir(&self) -> Result<()> {
        let dir = self
            .lock_file
            .parent()
            .ok_or_else(|| anyhow!("lock file path has no parent"))?;
        #[cfg(unix)]
        unix::ensure_private_dir(dir)?;
        #[cfg(windows)]
        fs::create_dir_all(dir).with_context(|| format!("Could not create {}", dir.display()))?;
        Ok(())
    }

    fn lock(&self) -> Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&self.lock_file)
            .with_context(|| format!("Could not open {}", self.lock_file.display()))?;
        // the holder may be exiting, so wait a little unless it answers
        let deadline = Instant::now() + CLAIM_TIMEOUT;
        while let Err(err) = file.try_lock_exclusive() {
            if err.raw_os_error() != fs2::lock_contended_error().raw_os_error() {
                return Err(err)
                    .with_context(|| format!("Could not lock {}", self.lock_file.display()));
            }
            if self.connect_raw().is_ok() || Instant::now() >= deadline {
                bail!("A daemon is already running at {}", self.describe());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(file)
    }

    /// Opens a raw connection (no handshake). Fails with [`NotRunning`] only if nothing
    /// is listening.
    pub fn connect_raw(&self) -> Result<Stream> {
        #[cfg(unix)]
        let stream = unix::connect(self);
        #[cfg(windows)]
        let stream = windows::connect(self);
        stream.map_err(|err| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
                NotRunning(self.describe()).into()
            }
            _ => anyhow::Error::new(err).context(format!(
                "Could not connect to the daemon at {}",
                self.describe()
            )),
        })
    }

    /// Connects and authenticates. Returns the two halves, ready for request frames.
    pub fn connect(&self) -> Result<Connection> {
        let stream = self.connect_raw()?;
        // before anything is sent: the endpoint's name is predictable, so another user
        // could be listening there
        self.check_server(&stream)?;
        let token = read_token(&self.token_file)?;
        let mut writer = SharedStream::new(stream);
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

    /// Client side: refuses to talk to a daemon that isn't ours.
    fn check_server(&self, stream: &Stream) -> Result<()> {
        #[cfg(windows)]
        windows::check_pipe_owner(stream, &windows::current_user_sid()?)?;
        self.check_peer(stream)
            .with_context(|| format!("Refusing to use {}", self.describe()))
    }

    /// Checks who is at the other end, before the handshake. On Linux they must run as our
    /// user.
    pub fn check_peer(&self, _stream: &Stream) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let creds = _stream
                .peer_creds()
                .context("Could not read peer credentials")?;
            let ours = unsafe { libc::geteuid() };
            match creds.euid() {
                Some(uid) if uid == ours => {}
                Some(uid) => bail!("the other end runs as uid {uid}, not as us ({ours})"),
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
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            return Err(err).with_context(|| format!("Could not replace {}", path.display()));
        }
        _ => {}
    }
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
    use interprocess::local_socket::{ConnectOptions, GenericFilePath};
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

    pub fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
        ConnectOptions::new()
            .name(
                endpoint
                    .socket
                    .as_os_str()
                    .to_fs_name::<GenericFilePath>()?,
            )
            .wait_mode(interprocess::ConnectWaitMode::Timeout(CONNECT_TIMEOUT))
            .connect_sync()
    }

    /// Call with the endpoint's lock held: any socket file there is then a crashed daemon's.
    pub fn listen(endpoint: &Endpoint) -> Result<Listener> {
        if endpoint.connect_raw().is_ok() {
            bail!("A daemon is already running at {}", endpoint.describe());
        }
        match fs::remove_file(&endpoint.socket) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(err).with_context(|| {
                    format!(
                        "Could not remove stale socket {}",
                        endpoint.socket.display()
                    )
                });
            }
            _ => {}
        }

        let name = endpoint
            .socket
            .as_os_str()
            .to_fs_name::<GenericFilePath>()?;
        #[allow(unused_mut)]
        let mut options = ListenerOptions::new().name(name).reclaim_name(false); // Endpoint::release removes it, under the lock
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
        // and the user as owner even when elevated, which clients check
        let sid = current_user_sid()?;
        let sddl = U16CString::from_str(format!("O:{sid}D:P(A;;GA;;;{sid})"))?;
        let name = endpoint.pipe.as_str().to_ns_name::<GenericNamespaced>()?;
        // A pipe name lives until every instance is closed, so a daemon that is still
        // exiting can hold it for a moment after it stopped answering. Wait that out, but
        // give up straight away if a daemon actually answers.
        let deadline = Instant::now() + CLAIM_TIMEOUT;
        loop {
            let attempt = ListenerOptions::new()
                .name(name.borrow())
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
                    if Instant::now() >= deadline {
                        return Err(err).with_context(|| {
                            format!("Could not listen on {}", endpoint.describe())
                        });
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    /// Goes through the pipe type because connecting by local socket name ignores the
    /// timeout on Windows, and would wait for ever on a daemon that stopped accepting.
    pub fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
        use interprocess::os::windows::named_pipe::{pipe_mode::Bytes, DuplexPipeStream};
        let path = PathBuf::from(endpoint.describe());
        let wait = interprocess::ConnectWaitMode::Timeout(CONNECT_TIMEOUT);
        let pipe = DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(path.as_path(), wait)?;
        Ok(Stream::NamedPipe(pipe.into()))
    }

    /// Checks that `sid` owns the pipe we connected to. Only the user (or an
    /// administrator) can create a pipe with that owner.
    pub fn check_pipe_owner(stream: &Stream, sid: &str) -> Result<()> {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
        use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSID};

        let Stream::NamedPipe(pipe) = stream;
        let mut owner: PSID = std::ptr::null_mut();
        let mut descriptor = std::ptr::null_mut();
        let owner = unsafe {
            let code = GetSecurityInfo(
                pipe.as_handle().as_raw_handle().cast(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            );
            if code != 0 {
                return Err(io::Error::from_raw_os_error(code as i32))
                    .context("Could not read the pipe's owner");
            }
            let owner = sid_to_string(owner); // points into `descriptor`
            LocalFree(descriptor.cast());
            owner?
        };
        if owner != sid {
            bail!("Refusing to use the daemon's pipe: it belongs to {owner}, not to us ({sid})");
        }
        Ok(())
    }

    /// `sid` must point to a valid SID.
    unsafe fn sid_to_string(sid: windows_sys::Win32::Security::PSID) -> Result<String> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

        let mut wide: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut wide) == 0 {
            return Err(io::Error::last_os_error()).context("ConvertSidToStringSidW failed");
        }
        let mut n = 0;
        while *wide.add(n) != 0 {
            n += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
        LocalFree(wide.cast());
        Ok(text)
    }

    /// The current user's SID as a string, e.g. `S-1-5-21-…-1001`.
    pub fn current_user_sid() -> Result<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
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
            sid_to_string(user.User.Sid)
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

    /// An endpoint of its own for each test.
    fn test_endpoint(name: &str) -> (PathBuf, Endpoint) {
        let id = format!("ytuff-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&id);
        let _ = fs::remove_dir_all(&dir);
        let endpoint = Endpoint {
            #[cfg(unix)]
            socket: dir.join("daemon.sock"),
            #[cfg(windows)]
            pipe: id,
            token_file: dir.join("daemon.token"),
            lock_file: dir.join("daemon.lock"),
        };
        (dir, endpoint)
    }

    #[test]
    fn only_one_daemon_can_claim_a_stale_endpoint() {
        let (dir, endpoint) = test_endpoint("claim");
        // a pipe dies with its process, so only Unix has a stale socket to race for
        let rounds = if cfg!(windows) { 2 } else { 100 };
        for round in 0..rounds {
            // what a crashed daemon leaves behind
            endpoint.prepare_dir().unwrap();
            fs::write(&endpoint.token_file, "stale").unwrap();
            #[cfg(unix)]
            drop(std::os::unix::net::UnixListener::bind(&endpoint.socket).unwrap());

            let start = std::sync::Barrier::new(3);
            let claims: Vec<Claim> = std::thread::scope(|scope| {
                let threads: Vec<_> = (0..3)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            endpoint.claim()
                        })
                    })
                    .collect();
                threads
                    .into_iter()
                    .filter_map(|t| t.join().unwrap().ok())
                    .collect()
            });
            assert_eq!(claims.len(), 1, "round {round}");
            for claim in claims {
                assert_eq!(read_token(&endpoint.token_file).unwrap(), claim.token);
                drop(claim.listener);
                endpoint.release(claim.lock);
            }
            assert!(!endpoint.token_file.exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_failed_connect_counts_as_not_running() {
        let (dir, endpoint) = test_endpoint("running");
        assert!(is_not_running(&endpoint.connect().err().unwrap()));

        let claim = endpoint.claim().unwrap();
        fs::remove_file(&endpoint.token_file).unwrap();
        let err = endpoint.connect().err().unwrap();
        assert!(!is_not_running(&err), "{err:#}");

        drop(claim.listener);
        endpoint.release(claim.lock);
        assert!(is_not_running(&endpoint.connect().err().unwrap()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn connecting_to_a_busy_pipe_times_out() {
        let (dir, endpoint) = test_endpoint("busy");
        let claim = endpoint.claim().unwrap();
        let _first = endpoint.connect_raw().unwrap(); // never accepted
        let start = Instant::now();
        let err = endpoint.connect_raw().err().unwrap();
        assert!(!is_not_running(&err), "{err:#}");
        assert!(start.elapsed() < CONNECT_TIMEOUT * 2);
        drop(claim);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_pipe_owned_by_someone_else_is_refused() {
        let (dir, endpoint) = test_endpoint("owner");
        let claim = endpoint.claim().unwrap();
        let stream = endpoint.connect_raw().unwrap();
        windows::check_pipe_owner(&stream, &windows::current_user_sid().unwrap()).unwrap();
        assert!(windows::check_pipe_owner(&stream, "S-1-5-18").is_err());
        drop(claim);
        let _ = fs::remove_dir_all(&dir);
    }
}
