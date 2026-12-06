//! Small helpers shared across `mcpls-core` modules.

use std::borrow::Cow;
use std::future::Future;
use std::io::Read as _;
use std::marker::PhantomData;
use std::num::NonZeroU64;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::string::FromUtf8Error;
use std::sync::{Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use futures::FutureExt as _;
use tokio::task::JoinHandle;

use crate::config::SizeLimit;
use crate::error::{BackgroundTask, Error};

/// A byte count that went over its limit.
///
/// The one shape of every "too large" error, so each reader reports the same
/// two numbers and converts it without re-spelling the fields. Only
/// [`Self::check`] and [`Self::check_limit`] build one, so `size` is always
/// above `max`.
///
/// # Examples
///
/// ```
/// use mcpls_core::error::{Error, SizeExceeded};
///
/// fn oversize(error: &Error) -> Option<&SizeExceeded> {
///     match error {
///         Error::FileSizeLimitExceeded(exceeded) => Some(exceeded),
///         _ => None,
///     }
/// }
/// # let _ = oversize;
/// ```
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
#[error("{size} bytes exceed the limit of {max} bytes")]
pub struct SizeExceeded {
    pub(crate) size: u64,
    pub(crate) max: NonZeroU64,
}

impl SizeExceeded {
    /// The size found, in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// The limit that was exceeded, in bytes; always below [`Self::size`].
    #[must_use]
    pub const fn max(&self) -> NonZeroU64 {
        self.max
    }

    /// Checks `size` against `max`.
    ///
    /// # Errors
    ///
    /// Returns the exceeded limit when `size` is over `max`.
    pub const fn check(size: u64, max: NonZeroU64) -> Result<(), Self> {
        if size > max.get() {
            return Err(Self { size, max });
        }
        Ok(())
    }

    /// Checks `size` against `limit`, which admits everything when unlimited.
    ///
    /// # Errors
    ///
    /// Returns the exceeded limit when `size` is over `limit`.
    pub const fn check_limit(size: u64, limit: SizeLimit) -> Result<(), Self> {
        match limit.get() {
            Some(max) => Self::check(size, max),
            None => Ok(()),
        }
    }
}

/// Why [`check_bounded_utf8`] rejected the bytes of a bounded read.
#[derive(thiserror::Error, Debug)]
pub enum BoundedUtf8Error {
    /// The bytes were longer than the limit.
    #[error(transparent)]
    TooLarge(#[from] SizeExceeded),
    /// The bytes were within the limit but not valid UTF-8.
    #[error(transparent)]
    InvalidUtf8(#[from] FromUtf8Error),
}

/// Checks `buf`'s length against `max` *before* UTF-8-validating it, so that
/// a multibyte character split by a bounded read's cap (see
/// [`SizeLimit::read_cap`]) is reported as oversized rather than as invalid
/// UTF-8.
///
/// Callers own the bounded read itself (sync or async filesystem I/O
/// differs by caller) and map the error onto their own error type.
///
/// # Errors
///
/// [`BoundedUtf8Error::TooLarge`] past `max`, otherwise
/// [`BoundedUtf8Error::InvalidUtf8`].
pub fn check_bounded_utf8(buf: Vec<u8>, max: SizeLimit) -> Result<String, BoundedUtf8Error> {
    SizeExceeded::check_limit(buf.len() as u64, max)?;
    Ok(String::from_utf8(buf)?)
}

/// Why [`RegularFile::open`] refused a path.
#[derive(thiserror::Error, Debug)]
pub enum OpenRegularFileError {
    /// Opening the path or reading its metadata failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The path is not a regular file (a FIFO, device, directory, ...).
    #[error("not a regular file")]
    NotRegular,
}

impl OpenRegularFileError {
    /// The caller-facing error for a failed open of `path`.
    ///
    /// Windows refuses to open a directory without backup semantics, so a
    /// `PermissionDenied` on a directory is [`crate::Error::NotARegularFile`],
    /// as it is on other platforms.
    pub(crate) fn into_error(self, path: &Path) -> crate::Error {
        match self {
            Self::Io(source)
                if cfg!(windows)
                    && source.kind() == std::io::ErrorKind::PermissionDenied
                    && path.is_dir() =>
            {
                crate::Error::NotARegularFile(path.to_path_buf())
            }
            Self::Io(source) => crate::Error::FileIo {
                path: path.to_path_buf(),
                source,
            },
            Self::NotRegular => crate::Error::NotARegularFile(path.to_path_buf()),
        }
    }
}

/// Why [`RegularFile::read_bounded`] did not return the file's bytes.
#[derive(thiserror::Error, Debug)]
pub enum ReadBoundedError {
    /// Reading the open file failed.
    #[error(transparent)]
    Io(std::io::Error),
    /// The file is larger than the allowed number of bytes; the size is its
    /// stat length, or the bytes read when the stat length understated them.
    #[error(transparent)]
    TooLarge(SizeExceeded),
}

/// Why [`read_regular_file_bounded`] did not return the file's bytes.
#[derive(thiserror::Error, Debug)]
pub enum BoundedFileError {
    /// The path could not be opened as a regular file.
    #[error(transparent)]
    Open(#[from] OpenRegularFileError),
    /// The open file could not be read within the limit.
    #[error(transparent)]
    Read(#[from] ReadBoundedError),
}

/// An open handle proven to refer to a regular file.
///
/// The type is checked on the handle itself, not on a separately stat'd path,
/// so an atomic replace between check and open cannot swap in something else.
/// On Unix the open uses `O_NONBLOCK`, so opening a FIFO (or a symlink to
/// one) returns at once instead of waiting for a writer, and `O_NOCTTY` keeps
/// a symlink to a tty from becoming the controlling terminal. On Windows the
/// handle must report `FILE_TYPE_DISK`, which rejects device names such as
/// `NUL`; Win32 has no non-blocking open, so the open itself can still wait on
/// a hostile path (see #442).
#[derive(Debug)]
pub struct RegularFile {
    file: std::fs::File,
    metadata: std::fs::Metadata,
}

impl RegularFile {
    /// Opens `path` and verifies on the open handle that it is a regular file.
    ///
    /// # Errors
    ///
    /// [`OpenRegularFileError::NotRegular`] for anything but a regular file
    /// and [`OpenRegularFileError::Io`] for open or metadata failures.
    pub fn open(path: &Path) -> Result<Self, OpenRegularFileError> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        Self::from_file(options.open(path)?)
    }

    /// Verifies that an already open `file` is a regular file.
    ///
    /// For callers that open through a containment-aware syscall; the handle
    /// must have been opened non-blocking on Unix, see the type docs.
    ///
    /// # Errors
    ///
    /// [`OpenRegularFileError::NotRegular`] for anything but a regular file
    /// and [`OpenRegularFileError::Io`] when the metadata cannot be read.
    pub fn from_file(file: std::fs::File) -> Result<Self, OpenRegularFileError> {
        // Must precede metadata(): GetFileInformationByHandle may fail for non-disk handles.
        #[cfg(windows)]
        if !winapi_util::file::typ(&file).is_ok_and(|file_type| file_type.is_disk()) {
            return Err(OpenRegularFileError::NotRegular);
        }
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(OpenRegularFileError::NotRegular);
        }
        Ok(Self { file, metadata })
    }

    /// Splits into the open handle and its metadata.
    #[must_use]
    pub fn into_parts(self) -> (std::fs::File, std::fs::Metadata) {
        (self.file, self.metadata)
    }

    /// The open handle.
    #[must_use]
    pub(crate) const fn file(&self) -> &std::fs::File {
        &self.file
    }

    /// Reads the file if it is at most `max` bytes.
    ///
    /// The stat length is checked first, then the read itself is capped at
    /// `max + 1` bytes, so a file that grows after the stat is still bounded.
    ///
    /// # Errors
    ///
    /// [`ReadBoundedError::TooLarge`] past `max` bytes and
    /// [`ReadBoundedError::Io`] when the read fails.
    pub fn read_bounded(self, max: NonZeroU64) -> Result<Vec<u8>, ReadBoundedError> {
        SizeExceeded::check(self.metadata.len(), max).map_err(ReadBoundedError::TooLarge)?;
        let mut buf = Vec::new();
        self.file
            .take(SizeLimit::read_cap_for(max))
            .read_to_end(&mut buf)
            .map_err(ReadBoundedError::Io)?;
        SizeExceeded::check(buf.len() as u64, max).map_err(ReadBoundedError::TooLarge)?;
        Ok(buf)
    }
}

/// Volume and file index of an open file, for comparing two handles.
///
/// Used where the platform has no safe way to ask an open handle for its path
/// (Windows). A volume that reports a zero index (some network or FUSE
/// volumes) makes every file on it compare equal, so the comparison fails open
/// there.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    volume: u64,
    index: u64,
}

#[cfg(windows)]
impl FileIdentity {
    /// Identity of an open handle.
    pub(crate) fn of_file(file: &std::fs::File) -> std::io::Result<Self> {
        let info = winapi_util::file::information(file)?;
        Ok(Self {
            volume: info.volume_serial_number(),
            index: info.file_index(),
        })
    }
}

/// Reads the regular file at `path` if it is at most `max` bytes, without ever
/// blocking on a special file. See [`RegularFile`] for the open semantics.
///
/// # Errors
///
/// [`BoundedFileError::Open`] when the path is not a regular file or cannot
/// be opened and [`BoundedFileError::Read`] when it is too large or unreadable.
pub fn read_regular_file_bounded(
    path: &Path,
    max: NonZeroU64,
) -> Result<Vec<u8>, BoundedFileError> {
    Ok(RegularFile::open(path)?.read_bounded(max)?)
}

/// Byte-length threshold for the LSP error message forwarded to the MCP
/// caller in [`crate::error::Error::LspServerError`] (#313).
///
/// Deliberately much larger than [`crate::util::MAX_LOG_STRING_BYTES`]
/// (used for this same error message in [`crate::lsp::LspClient::request`]'s own log
/// line): a legitimate LSP error (e.g. a verbose rust-analyzer
/// type-mismatch diagnostic reported through an error response) can run
/// into the low kilobytes, and that detail is useful to the calling model --
/// a log line should stay terse, but a truncated-to-200-bytes error handed
/// to the model would cut off real content on every longer-but-honest
/// error. Still far below #311's 256 KiB cache-entry cap: this string is
/// echoed directly into the MCP tool result / model context, not merely
/// cached.
pub const MAX_ERROR_MESSAGE_CALLER_BYTES: usize = 4 * 1024;

/// Marker appended to a truncated string; the returned string can be up to
/// `max_bytes + TRUNCATION_MARKER.len()` bytes, not exactly `max_bytes`.
pub const TRUNCATION_MARKER: &str = "... (truncated)";

/// Byte-length threshold for truncating an attacker-influenceable string
/// (an LSP server's error message, a malformed protocol line, ...) before
/// passing it to `truncate_str`/`truncate_string` for a single log line.
/// Shared by every call site with this purpose so they don't each pick their
/// own value -- see [`MAX_ERROR_MESSAGE_CALLER_BYTES`] for the
/// separate, deliberately larger budget for text forwarded to the MCP
/// caller rather than logged.
pub const MAX_LOG_STRING_BYTES: usize = 200;

/// Most bytes of client- or workspace-chosen name text (an option name, a JSON
/// key, a method name) echoed back in an error message.
pub const MAX_ECHOED_NAME_BYTES: usize = 256;

/// Most bytes of a workspace-controlled path echoed back in an error message.
pub const MAX_ECHOED_PATH_BYTES: usize = 1024;

/// Truncate `s` to at most `max_bytes` bytes, cutting on the last UTF-8 char
/// boundary at or before the limit and appending a truncation marker. The
/// returned string can be up to `max_bytes + TRUNCATION_MARKER.len()` bytes
/// when truncation occurs -- the marker is appended after the cut, not
/// counted against the limit.
///
/// `s` is typically attacker-influenceable (forwarded from a spawned LSP
/// server), so the cut point is found via `floor_char_boundary` rather than a
/// raw byte index, which would panic if it fell inside a multi-byte codepoint.
///
/// Always allocates a fresh `String`, even when `s` is already within the
/// limit. Prefer [`truncate_string`] when the caller already owns `s` and
/// truncation is expected to be rare, to skip that allocation on the common
/// path.
pub fn truncate_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let cut = s.floor_char_boundary(max_bytes);
    format!("{}{TRUNCATION_MARKER}", &s[..cut])
}

/// Truncate an owned `String` to at most `max_bytes` bytes in place (same
/// cut/marker semantics as [`truncate_str`]), returning `s` unchanged and
/// without allocating when it is already within the limit.
///
/// This is the common case on the hot paths that call it --
/// `NotificationCache::store_log`/`store_message` on every
/// `window/logMessage`/`showMessage`, and each diagnostic's `message` field
/// on every `publishDiagnostics` -- where [`truncate_str`]'s unconditional
/// `s.to_string()` would otherwise clone the message on every call just to
/// hand back an equivalent copy.
pub fn truncate_string(mut s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let cut = s.floor_char_boundary(max_bytes);
    s.truncate(cut);
    s.push_str(TRUNCATION_MARKER);
    s
}

/// `text` with control and deceptive characters escaped, then bounded to
/// `max_bytes` of escaped text, so a client- or server-controlled string can be
/// echoed in an error. The cut falls between escaped characters, so an escape
/// sequence is never split; [`TRUNCATION_MARKER`] follows a cut.
pub fn escape_bounded(text: &str, max_bytes: usize) -> String {
    let mut bounded = String::with_capacity(text.len().min(max_bytes));
    let mut buffer = [0; 4];
    for c in text.chars() {
        let escaped = escape_control(c.encode_utf8(&mut buffer));
        if bounded.len().saturating_add(escaped.len()) > max_bytes {
            bounded.push_str(TRUNCATION_MARKER);
            break;
        }
        bounded.push_str(&escaped);
    }
    bounded
}

/// Characters that forge or reorder text without being visible: zero-width
/// and bidirectional marks, line/paragraph separators and bidi overrides.
pub const fn is_deceptive_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Whether `c` could forge a log line or reorder displayed text, i.e. whether
/// [`escape_control`] rewrites it.
///
/// # Examples
///
/// ```
/// assert!(mcpls_core::needs_control_escape('\n'));
/// assert!(!mcpls_core::needs_control_escape('a'));
/// ```
#[must_use]
pub const fn needs_control_escape(c: char) -> bool {
    c.is_control() || is_deceptive_format_char(c)
}

/// Escape every control character, line/paragraph separator and bidi control
/// in `s` (`\n`, `\r`, `\t` by name, the rest as `\u{..}`), borrowing `s`
/// unchanged when it has none.
///
/// Applied wherever attacker-influenceable text (an LSP server's message)
/// reaches an error `Display`, and by the `mcpls` binary to every log field,
/// so it cannot forge log lines or reorder what an operator reads.
///
/// # Examples
///
/// ```
/// assert_eq!(mcpls_core::escape_control("ok\nERROR forged"), "ok\\nERROR forged");
/// assert_eq!(mcpls_core::escape_control("plain"), "plain");
/// ```
pub fn escape_control(s: &str) -> Cow<'_, str> {
    if !s.chars().any(needs_control_escape) {
        return Cow::Borrowed(s);
    }
    let mut escaped = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if needs_control_escape(c) => escaped.extend(c.escape_unicode()),
            c => escaped.push(c),
        }
    }
    Cow::Owned(escaped)
}

/// [`escape_control`] for an owned string: clean text is returned as is,
/// without a copy.
pub fn escape_control_owned(text: String) -> String {
    match escape_control(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(escaped) => escaped,
    }
}

/// Aborts the wrapped [`JoinHandle`] when dropped, including on an unwind out
/// of the enclosing scope -- unlike a bare `.abort()` call placed at the end
/// of a function body, which is skipped if that scope is left early (a
/// panic, or a future `?` added above it).
pub struct AbortOnDrop<'a, T>(pub(crate) &'a JoinHandle<T>);

impl<T> Drop for AbortOnDrop<'_, T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Spawns `work` on the runtime now and returns a future for its result.
///
/// The spawn happens when this function is called, not on the first poll, so an
/// `.await` placed between the call and the returned future cannot delay it.
/// Dropping the returned future detaches the task: `work` still runs to
/// completion, which makes this the tool for tails that must finish once begun.
///
/// A panic in `work` is re-raised on the caller while it still awaits; once the
/// caller is gone the panic is lost. An `Err` means the runtime shut down and
/// cancelled the task, so `work` did not finish.
///
/// # Errors
///
/// Returns the [`tokio::task::JoinError`] of a task cancelled by runtime
/// shutdown.
#[must_use = "dropping the future detaches the task; the work still runs"]
pub fn run_detached<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> impl Future<Output = Result<T, tokio::task::JoinError>> + Send {
    let handle = tokio::spawn(work);
    async move { handle.await.map_err(resume_panic) }
}

/// Re-raises a panicked join on the caller; returns `error` only for a task that
/// was cancelled, which happens when the runtime shuts down.
pub fn resume_panic(error: tokio::task::JoinError) -> tokio::task::JoinError {
    match error.try_into_panic() {
        Ok(payload) => std::panic::resume_unwind(payload),
        Err(cancelled) => cancelled,
    }
}

/// Runs `work` on the blocking pool, the one place that decides what a failed
/// blocking join means: a panic is re-raised on the caller (the panic hook logs
/// it once), so it is never read as a retryable or I/O condition.
///
/// # Errors
///
/// Returns [`Error::TaskFailed`] naming `task` when the runtime shut down and
/// cancelled the work.
pub async fn on_blocking_pool<T: Send + 'static>(
    task: BackgroundTask,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one wrapper the rule points to"
    )]
    let handle = tokio::task::spawn_blocking(work);
    handle.await.map_err(|source| Error::TaskFailed {
        task,
        source: resume_panic(source),
    })
}

/// The text of a panic payload, escaped and bounded like every other
/// logged attacker-influenced string (a truncation marker follows a cut).
///
/// The invariant holds by construction: the only constructor is
/// [`Self::from_payload`], so the text is safe to log verbatim on one line.
///
/// # Examples
///
/// ```
/// use mcpls_core::PanicMessage;
///
/// let payload: Box<dyn std::any::Any + Send> = Box::new("a\nERROR forged");
/// assert_eq!(PanicMessage::from_payload(payload.as_ref()).as_str(), "a\\nERROR forged");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicMessage(String);

impl PanicMessage {
    /// Builds the message from a panic payload; a payload that is neither
    /// `&str` nor `String` is named as non-string.
    #[must_use]
    pub fn from_payload(payload: &(dyn std::any::Any + Send)) -> Self {
        let text = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        Self(escape_bounded(text, MAX_LOG_STRING_BYTES))
    }

    /// The panic text of a failed task, or `None` when it was cancelled
    /// instead.
    pub(crate) fn from_join_error(error: tokio::task::JoinError) -> Option<Self> {
        error
            .try_into_panic()
            .ok()
            .map(|payload| Self::from_payload(payload.as_ref()))
    }

    /// The escaped, bounded text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PanicMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A future that panicked while being driven by [`catch_panic`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("task panicked: {message}")]
pub struct TaskPanicked {
    message: PanicMessage,
}

impl TaskPanicked {
    /// Best-effort text of the panic payload, escaped and bounded to
    /// [`MAX_LOG_STRING_BYTES`] when the panic was caught, so it is safe to log verbatim.
    #[must_use]
    pub fn message(&self) -> &str {
        self.message.as_str()
    }

    fn from_payload(payload: &(dyn std::any::Any + Send)) -> Self {
        Self {
            message: PanicMessage::from_payload(payload),
        }
    }
}

/// Drives `fut` to completion, turning a panic inside it into
/// [`TaskPanicked`] so supervised tasks share one containment path.
pub async fn catch_panic<T>(fut: impl Future<Output = T>) -> Result<T, TaskPanicked> {
    AssertUnwindSafe(fut)
        .catch_unwind()
        .await
        .map_err(|payload| TaskPanicked::from_payload(payload.as_ref()))
}

/// Decides when a repeating condition may be logged at `warn` again.
///
/// The first occurrence is due at once, later ones only once `every` has
/// passed since the last one that was due, so a source that repeats cannot
/// flood the log.
#[derive(Debug, Default)]
pub struct WarnLimiter {
    last: Option<Instant>,
}

impl WarnLimiter {
    /// The period most warnings use between two lines.
    pub const DEFAULT_PERIOD: Duration = Duration::from_mins(1);

    /// A limiter whose first warning is due at once.
    #[must_use]
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// Whether a warning is due at `now`; when it is, `now` becomes the new
    /// reference point.
    pub fn due(&mut self, now: Instant, every: Duration) -> bool {
        let due = self
            .last
            .is_none_or(|last| now.saturating_duration_since(last) > every);
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// How long a supervisor waits before rerunning a task that panicked.
#[derive(Debug, Clone, Copy)]
pub struct RestartDelays {
    /// Delay after the first panic; it doubles with each further one.
    pub first: Duration,
    /// Largest delay, also the period of the panic log line and the run time
    /// after which the delay starts over.
    pub max: Duration,
}

/// Restart pacing shared by every supervised task: the delay doubles from
/// [`RestartDelays::first`] up to [`RestartDelays::max`] (and starts over after
/// a run that lasted `max`), and a panic is logged at error level at most once
/// per `max`, so a task that panics at once does not flood the log.
#[derive(Debug)]
pub struct RestartBackoff {
    delays: RestartDelays,
    delay: Duration,
    limiter: WarnLimiter,
}

impl RestartBackoff {
    /// A backoff whose first restart waits `delays.first` and whose first
    /// panic is logged at once.
    ///
    /// One backoff belongs to one supervised task, so its delay and log
    /// throttle carry over between that task's restarts.
    #[must_use]
    pub const fn new(delays: RestartDelays) -> Self {
        Self {
            delays,
            delay: delays.first,
            limiter: WarnLimiter::new(),
        }
    }

    /// Logs the panic of a run that began at `started`, then waits out the
    /// restart delay. [`ControlFlow::Break`] when `cancel` fired meanwhile and
    /// the task must not run again.
    pub async fn after_panic(
        &mut self,
        what: crate::error::BackgroundTask,
        panicked: &TaskPanicked,
        started: tokio::time::Instant,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> ControlFlow<()> {
        let now = tokio::time::Instant::now();
        if now.saturating_duration_since(started) >= self.delays.max {
            self.delay = self.delays.first;
        }
        if self.limiter.due(now.into_std(), self.delays.max) {
            tracing::error!(
                panic = %panicked.message(),
                operation = %what,
                delay = ?self.delay,
                "task panicked; restarting it after the delay, it is not running until then"
            );
        }
        tokio::select! {
            () = cancel.cancelled() => return ControlFlow::Break(()),
            () = tokio::time::sleep(self.delay) => {}
        }
        self.delay = self.delay.saturating_mul(2).min(self.delays.max);
        ControlFlow::Continue(())
    }
}

/// Runs `run` to completion, rerunning it each time it panics after the
/// [`RestartBackoff`] delay, and stops once it returns or `cancel` fires during
/// the delay.
pub async fn supervise<Fut: Future<Output = ()>>(
    what: crate::error::BackgroundTask,
    mut run: impl FnMut() -> Fut,
    cancel: &tokio_util::sync::CancellationToken,
    delays: RestartDelays,
) {
    let mut backoff = RestartBackoff::new(delays);
    loop {
        let started = tokio::time::Instant::now();
        let Err(panicked) = catch_panic(run()).await else {
            return;
        };
        if backoff
            .after_panic(what, &panicked, started, cancel)
            .await
            .is_break()
        {
            return;
        }
    }
}

/// The serialized JSON length of `value`, measured without allocating the
/// text; `None` if serialization fails.
pub fn json_len(value: &impl serde::Serialize) -> Option<usize> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).ok()?;
    Some(counter.0)
}

/// Counts dropped frames and says when one is worth a warning: at most once
/// per [`WarnLimiter::DEFAULT_PERIOD`], so a flood cannot flood the log.
#[derive(Debug, Default)]
pub struct DropCounter {
    warn: WarnLimiter,
    suppressed: usize,
}

impl DropCounter {
    /// A counter whose first drop warns at once.
    pub const fn new() -> Self {
        Self {
            warn: WarnLimiter::new(),
            suppressed: 0,
        }
    }

    /// Records one drop at `now`. `Some(n)` when a warning is due, with `n` the
    /// drops silenced since the previous warning; the caller logs it once it
    /// holds no lock.
    pub fn record(&mut self, now: Instant) -> Option<usize> {
        if self.warn.due(now, WarnLimiter::DEFAULT_PERIOD) {
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }
}

/// Locks a `std::sync::Mutex`, recovering the guard if a previous holder
/// panicked while holding it.
///
/// Every lock guarded this way protects a short, synchronous, panic-free
/// critical section (a `HashMap`/`HashSet` lookup or insert), so poisoning
/// can only happen if an unrelated bug already panicked; refusing to unwind
/// the whole process a second time over stale poisoning is preferable to
/// deadlocking future calls.
pub fn lock_std<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Longest delay a deadline may be pushed out to: 30 years, which no process
/// outlives and `Instant` arithmetic still represents.
const FAR_FUTURE: Duration = Duration::from_hours(262_800);

/// `now + after`, saturating at 30 years so an absurd configured duration
/// cannot overflow `Instant` or end a wait at once; falls back to `now` only
/// if even that overflows.
#[cfg_attr(
    not(any(test, feature = "transport-http")),
    expect(dead_code, reason = "only the HTTP transport arms deadlines so far")
)]
pub fn deadline_after(now: tokio::time::Instant, after: Duration) -> tokio::time::Instant {
    now.checked_add(after)
        .or_else(|| now.checked_add(FAR_FUTURE))
        .unwrap_or(now)
}

/// `time - by`, or the epoch (or `time` itself when already earlier) when
/// that is not representable.
///
/// The result never exceeds `time`, so a lookback that overflows errs toward
/// covering more rather than nothing.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "first used by the file-watch sweeps")
)]
pub fn earlier_by(time: SystemTime, by: Duration) -> SystemTime {
    time.checked_sub(by)
        .unwrap_or_else(|| time.min(SystemTime::UNIX_EPOCH))
}

/// A closed enum whose variants are the members of a [`FlagSet`].
///
/// Implementors guarantee that [`Self::bit`] has exactly one bit set and
/// differs per variant, so at most eight variants fit.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "first implemented by the file-watch kinds")
)]
pub trait Flag: Copy {
    /// The single bit of this variant.
    fn bit(self) -> u8;
}

/// A set of [`Flag`]s stored in one byte.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "first used by the file-watch kinds")
)]
#[derive(Debug)]
pub struct FlagSet<F> {
    bits: u8,
    flags: PhantomData<fn() -> F>,
}

impl<F> Clone for FlagSet<F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<F> Copy for FlagSet<F> {}

impl<F> Default for FlagSet<F> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<F> PartialEq for FlagSet<F> {
    fn eq(&self, other: &Self) -> bool {
        self.bits == other.bits
    }
}

impl<F> Eq for FlagSet<F> {}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "first used by the file-watch kinds")
)]
impl<F> FlagSet<F> {
    /// The set with no flag.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            bits: 0,
            flags: PhantomData,
        }
    }

    /// Whether no flag is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.bits == 0
    }

    /// The flags in `self` or `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            bits: self.bits | other.bits,
            flags: PhantomData,
        }
    }

    /// The flags in both `self` and `other`; may be empty.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self {
            bits: self.bits & other.bits,
            flags: PhantomData,
        }
    }

    /// Whether any flag of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.bits & other.bits != 0
    }

    /// Whether every set flag is one of `other`'s; true for the empty set.
    #[must_use]
    pub const fn within(self, other: Self) -> bool {
        self.bits & !other.bits == 0
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "first used by the file-watch kinds")
)]
impl<F: Flag> FlagSet<F> {
    /// The set holding only `flag`.
    #[must_use]
    pub fn of(flag: F) -> Self {
        Self {
            bits: flag.bit(),
            flags: PhantomData,
        }
    }

    /// `self` plus `flag`.
    #[must_use]
    pub fn with(self, flag: F) -> Self {
        self.union(Self::of(flag))
    }

    /// Whether `flag` is set.
    #[must_use]
    pub fn contains(self, flag: F) -> bool {
        self.bits & flag.bit() != 0
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Probe {
        A,
        B,
        C,
    }

    impl Flag for Probe {
        fn bit(self) -> u8 {
            match self {
                Self::A => 1,
                Self::B => 1 << 1,
                Self::C => 1 << 2,
            }
        }
    }

    #[test]
    fn flag_bits_are_single_and_distinct() {
        let bits = [Probe::A, Probe::B, Probe::C].map(Flag::bit);

        assert!(bits.iter().all(|bit| bit.is_power_of_two()));
        assert_eq!(bits.iter().fold(0, |all, bit| all | bit).count_ones(), 3);
    }

    #[test]
    fn flag_set_operations_are_pure_set_algebra() {
        let ab = FlagSet::of(Probe::A).with(Probe::B);
        let bc = FlagSet::of(Probe::B).with(Probe::C);

        assert!(ab.contains(Probe::A) && !ab.contains(Probe::C));
        assert_eq!(ab.intersection(bc), FlagSet::of(Probe::B));
        assert_eq!(ab.union(bc).intersection(ab), ab);
        assert!(ab.intersects(bc));
        assert!(!ab.intersects(FlagSet::of(Probe::C)));
        assert!(FlagSet::of(Probe::B).within(ab));
        assert!(!ab.within(bc));
        assert!(FlagSet::<Probe>::empty().within(ab));
        assert!(FlagSet::<Probe>::default().is_empty());
        assert!(ab.intersection(FlagSet::of(Probe::C)).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_after_saturates_at_the_far_future() {
        let now = tokio::time::Instant::now();

        assert_eq!(deadline_after(now, Duration::MAX), now + FAR_FUTURE);
    }

    #[test]
    fn earlier_by_on_a_time_before_the_epoch_never_moves_later() {
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(5);

        assert!(earlier_by(before, Duration::MAX) <= before);
    }

    #[tokio::test(start_paused = true)]
    async fn after_panic_escapes_the_panic_payload_in_the_log() {
        use tracing_subscriber::prelude::*;

        let logs = crate::test_lsp::CapturedLogs::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let panicked = catch_panic(async { panic!("ok\nERROR forged") })
            .await
            .unwrap_err();
        let mut backoff = RestartBackoff::new(RestartDelays {
            first: Duration::from_secs(1),
            max: Duration::from_secs(8),
        });
        let _guard = tracing::subscriber::set_default(subscriber);
        let flow = backoff
            .after_panic(
                crate::error::BackgroundTask::SessionDelivery,
                &panicked,
                tokio::time::Instant::now(),
                &cancel,
            )
            .await;
        assert!(flow.is_break());
        let fields = logs.fields_at(tracing::Level::ERROR);
        let panic = fields
            .iter()
            .find(|f| f.starts_with("panic="))
            .expect("panic field");
        assert!(!panic.contains('\n'), "{panic}");
        assert!(panic.contains("ok\\nERROR forged"), "{panic}");
    }

    #[test]
    fn json_len_matches_the_serialized_length() {
        let value = serde_json::json!({"a": [1, "é\n", null]});
        assert_eq!(
            json_len(&value),
            Some(serde_json::to_vec(&value).unwrap().len())
        );
    }

    #[test]
    fn json_len_is_none_when_serialization_fails() {
        use std::collections::HashMap;
        let unserializable: HashMap<(u8, u8), u8> = HashMap::from([((1, 2), 3)]);
        assert_eq!(json_len(&unserializable), None);
    }

    #[test]
    fn warn_limiter_is_due_at_first_and_then_once_per_interval() {
        let every = Duration::from_mins(1);
        let start = Instant::now();
        let mut limiter = WarnLimiter::default();
        assert!(limiter.due(start, every));
        assert!(!limiter.due(start + Duration::from_secs(1), every));
        assert!(!limiter.due(start + every, every));
        assert!(limiter.due(start + every + Duration::from_millis(1), every));
        assert!(!limiter.due(start + every + Duration::from_secs(2), every));
    }

    #[test]
    fn drop_counter_warns_once_per_period_and_counts_the_silenced() {
        let mut counter = DropCounter::new();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);

        assert_eq!(counter.record(at(0)), Some(0));
        assert_eq!(counter.record(at(1)), None);
        assert_eq!(counter.record(at(2)), None);
        assert_eq!(counter.record(at(61)), Some(2));
    }

    /// #659: a panic in the blocking work reaches the caller instead of
    /// being swallowed by the blocking pool.
    #[tokio::test]
    async fn on_blocking_pool_returns_the_value_and_propagates_a_panic() {
        let task = BackgroundTask::ServerPlanning;
        assert_eq!(on_blocking_pool(task, || 7).await.unwrap(), 7);

        let panicked = catch_panic(on_blocking_pool(task, || -> u8 {
            panic!("planning exploded")
        }))
        .await
        .unwrap_err();
        assert_eq!(panicked.message(), "planning exploded");
    }

    /// #679: the work runs on a blocking-pool thread, not on the caller's.
    #[tokio::test]
    async fn on_blocking_pool_runs_off_the_calling_thread() {
        let caller = std::thread::current().id();
        let worker = on_blocking_pool(BackgroundTask::ServerPlanning, || {
            std::thread::current().id()
        })
        .await
        .unwrap();
        assert_ne!(caller, worker);
    }

    #[tokio::test]
    async fn run_detached_spawns_eagerly_and_survives_a_dropped_caller() {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let pending = run_detached(async move {
            tokio::task::yield_now().await;
            let _ = done_tx.send(());
        });
        drop(pending);
        assert_eq!(done_rx.await, Ok(()));
    }

    #[tokio::test]
    async fn run_detached_returns_the_value() {
        assert_eq!(run_detached(async { 3 }).await.ok(), Some(3));
    }

    #[tokio::test]
    async fn catch_panic_passes_value_through() {
        assert_eq!(catch_panic(async { 7 }).await, Ok(7));
    }

    #[tokio::test]
    async fn catch_panic_reports_str_and_string_payloads() {
        let from_str = catch_panic(async { panic!("static boom") }).await;
        assert_eq!(from_str.unwrap_err().message(), "static boom");
        let detail = 42;
        let from_string = catch_panic(async { panic!("boom {detail}") }).await;
        assert_eq!(from_string.unwrap_err().message(), "boom 42");
    }

    #[test]
    fn lock_std_recovers_poisoned_mutex() {
        let mutex = std::sync::Arc::new(StdMutex::new(1));
        let poisoner = std::sync::Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock().unwrap();
            panic!("poison");
        })
        .join();
        assert_eq!(*lock_std(&mutex), 1);
    }

    #[test]
    fn read_regular_file_bounded_reads_within_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(read_regular_file_bounded(&path, limit(2)).unwrap(), b"{}");
        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            read_regular_file_bounded(&empty, limit(2)).unwrap().len(),
            0
        );
    }

    fn limit(max: u64) -> NonZeroU64 {
        NonZeroU64::new(max).unwrap()
    }

    #[test]
    fn regular_file_open_into_parts_returns_handle_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"abc").unwrap();
        let (_handle, metadata) = RegularFile::open(&path).unwrap().into_parts();
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), 3);
    }

    #[test]
    fn regular_file_open_missing_path_is_io_not_found() {
        let dir = tempfile::tempdir().unwrap();
        assert_matches!(
            RegularFile::open(&dir.path().join("missing")),
            Err(OpenRegularFileError::Io(ref e)) if e.kind() == std::io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_open_rejects_directory_and_fifo_as_not_regular() {
        let dir = tempfile::tempdir().unwrap();
        assert_matches!(
            RegularFile::open(dir.path()),
            Err(OpenRegularFileError::NotRegular)
        );
        let fifo = dir.path().join("fifo");
        crate::test_lsp::make_fifo(&fifo);
        assert_matches!(
            RegularFile::open(&fifo),
            Err(OpenRegularFileError::NotRegular)
        );
    }

    #[cfg(unix)]
    #[test]
    fn regular_file_open_follows_symlink_to_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"abc").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (_handle, metadata) = RegularFile::open(&link).unwrap().into_parts();
        assert!(metadata.is_file());
        assert_eq!(metadata.len(), 3);
    }

    #[cfg(windows)]
    #[test]
    fn regular_file_open_rejects_nul_device_as_not_regular() {
        assert_matches!(
            RegularFile::open(Path::new("NUL")),
            Err(OpenRegularFileError::NotRegular)
        );
    }

    #[test]
    fn read_regular_file_bounded_rejects_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        std::fs::write(&path, b"{ }").unwrap();
        assert_matches!(
            read_regular_file_bounded(&path, limit(2)),
            Err(BoundedFileError::Read(ReadBoundedError::TooLarge(SizeExceeded { size: 3, max }))) if max == limit(2)
        );
    }

    #[test]
    fn read_regular_file_bounded_rejects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let result = read_regular_file_bounded(dir.path(), limit(10));
        #[cfg(unix)]
        assert_matches!(
            result,
            Err(BoundedFileError::Open(OpenRegularFileError::NotRegular))
        );
        // Windows refuses to open a directory as a file before the type check runs.
        #[cfg(windows)]
        assert_matches!(result, Err(BoundedFileError::Open(OpenRegularFileError::Io(ref e))) if e.kind() == std::io::ErrorKind::PermissionDenied);
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_file_bounded_does_not_block_on_fifo_or_symlink_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        crate::test_lsp::make_fifo(&fifo);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&fifo, &link).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcomes = [fifo, link].map(|path| read_regular_file_bounded(&path, limit(10)));
            tx.send(outcomes).unwrap();
        });
        let outcomes = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("reading a FIFO must not block"));
        for outcome in outcomes {
            assert_matches!(
                outcome,
                Err(BoundedFileError::Open(OpenRegularFileError::NotRegular))
            );
        }
    }

    #[test]
    fn escape_control_borrows_clean_text() {
        assert_matches!(escape_control("plain ✓"), Cow::Borrowed("plain ✓"));
    }

    #[test]
    fn escape_control_escapes_newlines_and_escape_sequences() {
        assert_eq!(
            escape_control("a\nb\r\tc\x1b[31m"),
            "a\\nb\\r\\tc\\u{1b}[31m"
        );
    }

    #[test]
    fn escape_control_escapes_line_separators_and_bidi_controls() {
        assert_eq!(
            escape_control("a\u{2028}b\u{2029}c\u{202E}d\u{2066}e\u{200F}f\u{061C}g"),
            "a\\u{2028}b\\u{2029}c\\u{202e}d\\u{2066}e\\u{200f}f\\u{61c}g"
        );
    }

    #[test]
    fn escape_control_escapes_forged_log_line() {
        assert_eq!(escape_control("ok\nERROR forged"), "ok\\nERROR forged");
    }

    #[test]
    fn truncate_with_zero_budget_keeps_only_marker() {
        assert_eq!(truncate_str("é", 0), TRUNCATION_MARKER);
        assert_eq!(truncate_string("abc".to_owned(), 0), TRUNCATION_MARKER);
    }

    fn size(max: u64) -> SizeLimit {
        SizeLimit::from_static(max)
    }

    #[test]
    fn size_exceeded_exposes_both_numbers_through_accessors() {
        let max = NonZeroU64::new(4).unwrap();
        let exceeded = SizeExceeded::check(9, max).unwrap_err();

        assert_eq!((exceeded.size(), exceeded.max()), (9, max));
    }

    #[test]
    fn size_exceeded_check_admits_up_to_the_limit_and_reports_both_numbers() {
        let max = NonZeroU64::new(4).unwrap();
        assert_eq!(SizeExceeded::check(4, max), Ok(()));
        assert_eq!(
            SizeExceeded::check(5, max),
            Err(SizeExceeded { size: 5, max })
        );
        assert_eq!(
            SizeExceeded::check_limit(u64::MAX, SizeLimit::UNLIMITED),
            Ok(())
        );
        assert_eq!(
            SizeExceeded::check_limit(5, size(4)),
            Err(SizeExceeded { size: 5, max })
        );
        assert_eq!(
            SizeExceeded { size: 5, max }.to_string(),
            "5 bytes exceed the limit of 4 bytes"
        );
    }

    #[test]
    fn check_bounded_utf8_within_limit() {
        assert_eq!(
            check_bounded_utf8(b"hello".to_vec(), size(10)).unwrap(),
            "hello"
        );
    }

    #[test]
    fn check_bounded_utf8_too_large() {
        assert_matches!(
            check_bounded_utf8(b"hello".to_vec(), size(4)),
            Err(BoundedUtf8Error::TooLarge(SizeExceeded { size: 5, max })) if max.get() == 4
        );
    }

    #[test]
    fn check_bounded_utf8_unlimited() {
        let text = check_bounded_utf8(b"a".repeat(1000), SizeLimit::UNLIMITED).unwrap();
        assert_eq!(text.len(), 1000);
    }

    #[test]
    fn check_bounded_utf8_invalid_utf8_within_limit() {
        assert_matches!(
            check_bounded_utf8(vec![0xFF, 0xFE], size(10)),
            Err(BoundedUtf8Error::InvalidUtf8(_))
        );
    }

    /// A multibyte character split by the bound must be reported as
    /// oversized, not as invalid UTF-8 -- the ordering this helper exists to
    /// preserve across both call sites.
    #[test]
    fn check_bounded_utf8_reports_oversized_before_invalid_utf8() {
        let mut buf = "é".repeat(3).into_bytes();
        buf.truncate(5);
        assert_matches!(
            check_bounded_utf8(buf, size(4)),
            Err(BoundedUtf8Error::TooLarge(SizeExceeded { size: 5, .. }))
        );
    }

    #[test]
    fn no_truncation_at_or_below_limit() {
        let exact = "a".repeat(10);
        assert_eq!(truncate_str(&exact, 10), exact);
        assert_eq!(truncate_str("", 10), "");
    }

    #[test]
    fn truncates_just_above_limit() {
        let message = "a".repeat(11);
        assert_eq!(
            truncate_str(&message, 10),
            format!("{}... (truncated)", "a".repeat(10))
        );
    }

    #[test]
    fn handles_multibyte_char_boundary() {
        // Each 'é' is 2 bytes; a raw byte-index cut at 5 would fall inside one.
        let message = "é".repeat(10);
        let truncated = truncate_str(&message, 5);
        assert!(truncated.starts_with(&"é".repeat(2)));
        assert!(truncated.ends_with("... (truncated)"));
    }

    #[test]
    fn truncate_string_no_truncation_at_or_below_limit() {
        let exact = "a".repeat(10);
        assert_eq!(truncate_string(exact.clone(), 10), exact);
        assert_eq!(truncate_string(String::new(), 10), "");
    }

    #[test]
    fn truncate_string_truncates_just_above_limit() {
        let message = "a".repeat(11);
        assert_eq!(
            truncate_string(message, 10),
            format!("{}... (truncated)", "a".repeat(10))
        );
    }

    #[test]
    fn truncate_string_handles_multibyte_char_boundary() {
        let message = "é".repeat(10);
        let truncated = truncate_string(message, 5);
        assert!(truncated.starts_with(&"é".repeat(2)));
        assert!(truncated.ends_with("... (truncated)"));
    }

    #[test]
    fn truncate_str_and_truncate_string_agree() {
        let message = "x".repeat(500);
        assert_eq!(truncate_str(&message, 100), truncate_string(message, 100));
    }
}
