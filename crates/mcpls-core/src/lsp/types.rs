//! JSON-RPC 2.0 message types for LSP communication.

use std::borrow::Cow;

use lsp_types::Uri;
// Re-export LSP notification types from lsp_types to avoid duplication.
pub use lsp_types::{
    LogMessageParams, ProgressParams, PublishDiagnosticsParams, ShowMessageParams,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use thiserror::Error as ThisError;
use tracing::debug;

/// JSON-RPC protocol version carried by every message.
pub const JSONRPC_VERSION: &str = "2.0";

/// The `"jsonrpc": "2.0"` member of a message: serializes as [`JSONRPC_VERSION`]
/// and refuses to deserialize from anything else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JsonRpcVersion;

impl Serialize for JsonRpcVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(JSONRPC_VERSION)
    }
}

impl<'de> Deserialize<'de> for JsonRpcVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let version = Cow::<str>::deserialize(deserializer)?;
        (version == JSONRPC_VERSION)
            .ok_or_else(|| {
                de::Error::invalid_value(de::Unexpected::Str(&version), &JSONRPC_VERSION)
            })
            .map(|()| Self)
    }
}

/// JSON-RPC 2.0 request message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// JSON-RPC version, always "2.0".
    pub jsonrpc: JsonRpcVersion,
    /// Request identifier.
    pub id: RequestId,
    /// Method name.
    pub method: String,
    /// Optional method parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC 2.0 response message.
///
/// Deserializing keeps the `error` of a response that carries both `result`
/// and `error` (so the server's code still drives the retry on -32801/-32802),
/// and reads one that carries neither as a `null` result. Outbound replies use
/// the outbound reply type instead.
#[derive(Debug, Clone)]
pub struct JsonRpcResponse {
    /// JSON-RPC version, always "2.0".
    pub jsonrpc: JsonRpcVersion,
    /// Request identifier.
    pub id: RequestId,
    /// How the request ended.
    pub outcome: JsonRpcOutcome,
}

impl<'de> Deserialize<'de> for JsonRpcResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // A present `result: null` must stay distinguishable from an absent one.
        fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
            Value::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        struct Raw {
            jsonrpc: JsonRpcVersion,
            id: RequestId,
            #[serde(default, deserialize_with = "present")]
            result: Option<Value>,
            #[serde(default)]
            error: Option<JsonRpcError>,
        }

        let Raw {
            jsonrpc,
            id,
            result,
            error,
        } = Raw::deserialize(deserializer)?;
        let outcome = match (result, error) {
            (Some(_), Some(error)) => {
                debug!(
                    ?id,
                    "Response carries both result and error; keeping the error"
                );
                JsonRpcOutcome::Error(error)
            }
            (Some(result), None) => JsonRpcOutcome::Result(result),
            (None, Some(error)) => JsonRpcOutcome::Error(error),
            (None, None) => JsonRpcOutcome::Result(Value::Null),
        };
        Ok(Self {
            jsonrpc,
            id,
            outcome,
        })
    }
}

/// JSON-RPC 2.0 notification message (no response expected).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    /// JSON-RPC version, always "2.0".
    pub jsonrpc: JsonRpcVersion,
    /// Method name.
    pub method: String,
    /// Optional method parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// JSON-RPC error object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    /// Error code.
    pub code: i32,
    /// Error message.
    pub message: String,
    /// Optional additional error data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    /// An error object with `code` and `message` and no data.
    #[must_use]
    pub fn new(code: lsp_types::ErrorCodes, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            data: None,
        }
    }
}

/// How a JSON-RPC response ends: a result or an error, never both and never
/// neither.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JsonRpcOutcome {
    /// The request succeeded with this result (`null` included).
    Result(Value),
    /// The request failed.
    Error(JsonRpcError),
}

impl From<Result<Value, JsonRpcError>> for JsonRpcOutcome {
    fn from(outcome: Result<Value, JsonRpcError>) -> Self {
        match outcome {
            Ok(result) => Self::Result(result),
            Err(error) => Self::Error(error),
        }
    }
}

/// A JSON-RPC 2.0 response mcpls sends to the server: the one place the
/// outbound envelope is built.
#[derive(Debug, Clone, Serialize)]
pub struct JsonRpcReply {
    jsonrpc: JsonRpcVersion,
    id: RequestId,
    #[serde(flatten)]
    outcome: JsonRpcOutcome,
}

impl JsonRpcReply {
    /// A reply to request `id`.
    #[must_use]
    pub const fn new(id: RequestId, outcome: JsonRpcOutcome) -> Self {
        Self {
            jsonrpc: JsonRpcVersion,
            id,
            outcome,
        }
    }
}

/// Request ID can be a number or string per JSON-RPC 2.0.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    /// Numeric request ID.
    Number(i64),
    /// String request ID.
    String(String),
}

/// Why an inbound frame could not be decoded.
///
/// # Examples
///
/// ```
/// use mcpls_core::lsp::UndecodableReason;
///
/// assert_ne!(
///     UndecodableReason::Malformed,
///     UndecodableReason::Oversized { bytes: 11 * 1024 * 1024 }
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UndecodableReason {
    /// The body is not a decodable message: not JSON, nested too deeply, or
    /// not shaped like a request, response or notification.
    Malformed,
    /// The frame announced more bytes than the transport buffers; it was
    /// skipped in constant memory and only its envelope was read.
    Oversized {
        /// The announced `Content-Length`.
        bytes: usize,
    },
}

/// A file URI short enough to be retained per file: at most
/// [`BoundedUri::MAX_BYTES`] bytes.
///
/// Every place that remembers a `publishDiagnostics` URI (the diagnostics cache
/// and the mailbox's list of lost files) holds it up to 1000 times per server,
/// so the length is bounded once, here, instead of being re-checked by each
/// holder.
///
/// # Examples
///
/// ```
/// use lsp_types::Uri;
/// use mcpls_core::lsp::BoundedUri;
///
/// let short = Uri::from("file:///workspace/main.rs".to_owned());
/// assert!(BoundedUri::try_from(short).is_ok());
///
/// let long = Uri::from(format!("file:///{}", "u".repeat(BoundedUri::MAX_BYTES)));
/// let err = BoundedUri::try_from(long).unwrap_err();
/// assert!(err.bytes > BoundedUri::MAX_BYTES);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedUri(Uri);

impl BoundedUri {
    /// Longest URI kept, in bytes; far above any real path (`PATH_MAX` is 1-4
    /// KiB).
    pub const MAX_BYTES: usize = 16 * 1024;

    /// The URI.
    #[must_use]
    pub const fn uri(&self) -> &Uri {
        &self.0
    }

    /// The URI of a JSON `uri` member, if it is a valid URI within the bound.
    /// The one reading of a publish's `uri`, shared by every path that looks
    /// at one: the bound is checked on the string before anything is copied.
    fn of_value_ref(value: &Value) -> Option<Self> {
        if value.as_str()?.len() > Self::MAX_BYTES {
            return None;
        }
        Uri::deserialize(value)
            .ok()
            .and_then(|uri| Self::try_from(uri).ok())
    }
}

/// A URI past [`BoundedUri::MAX_BYTES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ThisError)]
#[error("URI of {bytes} bytes exceeds the {max} byte bound", max = BoundedUri::MAX_BYTES)]
pub struct UriTooLong {
    /// The length of the rejected URI in bytes.
    pub bytes: usize,
}

impl TryFrom<Uri> for BoundedUri {
    type Error = UriTooLong;

    /// `uri` if it is at most [`Self::MAX_BYTES`] bytes long.
    fn try_from(uri: Uri) -> Result<Self, UriTooLong> {
        let bytes = uri.as_ref().len();
        if bytes <= Self::MAX_BYTES {
            Ok(Self(uri))
        } else {
            Err(UriTooLong { bytes })
        }
    }
}

/// A `textDocument/publishDiagnostics` that never reached the cache.
///
/// Its frame could not be decoded, or it named a URI past
/// [`BoundedUri::MAX_BYTES`], so the diagnostics cached before it are no longer
/// known to be current.
///
/// # Examples
///
/// ```
/// use lsp_types::Uri;
/// use mcpls_core::lsp::{BoundedUri, LostPublish};
///
/// let uri = BoundedUri::try_from(Uri::from("file:///workspace/main.rs".to_owned())).unwrap();
/// assert_ne!(LostPublish::File(uri), LostPublish::Unidentified);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LostPublish {
    /// The publish named this file, exactly as the server spelled it.
    File(BoundedUri),
    /// The file could not be read or is named past the bound, so every file of
    /// the server is suspect.
    Unidentified,
}

impl LostPublish {
    /// The loss of a publish whose `params` were `params`, named by the same
    /// reading of `params.uri` that the decoder of a publish uses.
    pub(crate) fn of_params(params: Option<&Value>) -> Self {
        params
            .and_then(|params| params.get("uri"))
            .and_then(BoundedUri::of_value_ref)
            .map_or(Self::Unidentified, Self::File)
    }
}

/// What a dropped, undecodable notification was.
///
/// # Examples
///
/// ```
/// use mcpls_core::lsp::{DroppedNotification, LostPublish};
///
/// let dropped = DroppedNotification::Publish(LostPublish::Unidentified);
/// assert_ne!(dropped, DroppedNotification::Other);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DroppedNotification {
    /// A `publishDiagnostics`, whose loss the diagnostics cache must show.
    Publish(LostPublish),
    /// Any other notification; nothing depends on it.
    Other,
}

/// Whether `method` is `textDocument/publishDiagnostics`.
pub fn is_publish_diagnostics(method: &str) -> bool {
    matches!(
        lsp_types::LspNotificationMethod::from(method),
        lsp_types::LspNotificationMethod::TextDocumentPublishDiagnostics
    )
}

/// Inbound message from LSP server.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum InboundMessage {
    /// Response to a request.
    Response(JsonRpcResponse),
    /// Request from server to client.
    Request(JsonRpcRequest),
    /// Notification from server.
    Notification(JsonRpcNotification),
    /// A response whose body could not be decoded (for example a result
    /// nested deeper than the JSON parser allows) but whose framing and `id`
    /// were intact: only the request it answers fails, the connection stays
    /// up.
    UndecodableResponse {
        /// Identifier of the request the response answers.
        id: RequestId,
        /// Why the body was lost.
        reason: UndecodableReason,
    },
    /// A server request whose body could not be decoded but whose framing
    /// and `id` were intact: it is answered with an error and the connection
    /// stays up.
    UndecodableRequest {
        /// Identifier of the request to answer.
        id: RequestId,
        /// Why the body was lost.
        reason: UndecodableReason,
    },
    /// A server notification that could not be decoded.
    UndecodableNotification(DroppedNotification),
    /// A framed message that is not JSON, or that carries nothing to tell what
    /// it was or whom it addresses; it is dropped.
    UndecodableFrame,
}

impl InboundMessage {
    /// Whether this message stands for a frame that could not be decoded.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::lsp::{DroppedNotification, InboundMessage, RequestId, UndecodableReason};
    ///
    /// let lost = InboundMessage::UndecodableResponse {
    ///     id: RequestId::Number(1),
    ///     reason: UndecodableReason::Malformed,
    /// };
    /// assert!(lost.is_undecodable());
    /// assert!(InboundMessage::UndecodableNotification(DroppedNotification::Other).is_undecodable());
    /// ```
    #[must_use]
    pub const fn is_undecodable(&self) -> bool {
        matches!(
            self,
            Self::UndecodableResponse { .. }
                | Self::UndecodableRequest { .. }
                | Self::UndecodableNotification(_)
                | Self::UndecodableFrame
        )
    }
}

/// Typed LSP notification variants.
///
/// Uses types from `lsp_types` crate for LSP-standard notifications.
#[derive(Debug)]
#[non_exhaustive]
pub enum LspNotification {
    /// textDocument/publishDiagnostics
    PublishDiagnostics(DecodedPublish),
    /// A `textDocument/publishDiagnostics` whose params did not decode.
    LostPublish(LostPublish),
    /// window/logMessage
    LogMessage(LogMessageParams),
    /// window/showMessage
    ShowMessage(ShowMessageParams),
    /// $/progress
    Progress(ProgressParams),
    /// Unknown or unhandled notification
    Other {
        /// Method name.
        method: Cow<'static, str>,
        /// Optional parameters.
        params: Option<serde_json::Value>,
    },
}

/// A decoded `textDocument/publishDiagnostics` whose URI is within
/// [`BoundedUri::MAX_BYTES`].
///
/// The bound is proved once, when the frame is decoded, so no later stage
/// (mailbox, cache key, resolver) has to check it again.
///
/// # Examples
///
/// ```
/// use lsp_types::{PublishDiagnosticsParams, Uri};
/// use mcpls_core::lsp::DecodedPublish;
///
/// let params = PublishDiagnosticsParams {
///     uri: Uri::from("file:///workspace/main.rs".to_owned()),
///     diagnostics: Vec::new(),
///     version: Some(3),
/// };
/// let publish = DecodedPublish::try_from(params).unwrap();
/// assert_eq!(publish.version(), Some(3));
/// ```
#[derive(Debug)]
pub struct DecodedPublish {
    uri: BoundedUri,
    version: Option<i32>,
    diagnostics: Vec<lsp_types::Diagnostic>,
}

impl DecodedPublish {
    /// The file the server published for, exactly as it spelled it.
    #[must_use]
    pub const fn uri(&self) -> &BoundedUri {
        &self.uri
    }

    /// The published file URI.
    #[must_use]
    pub const fn file_uri(&self) -> &lsp_types::Uri {
        self.uri.uri()
    }

    /// The document version the diagnostics are for, if the server said.
    #[must_use]
    pub const fn version(&self) -> Option<i32> {
        self.version
    }

    /// The diagnostics as published.
    #[must_use]
    pub fn diagnostics(&self) -> &[lsp_types::Diagnostic] {
        &self.diagnostics
    }

    /// The diagnostics, for in-place redaction before they are retained.
    pub fn diagnostics_mut(&mut self) -> &mut [lsp_types::Diagnostic] {
        &mut self.diagnostics
    }

    /// The URI, version and diagnostics.
    #[must_use]
    pub fn into_parts(self) -> (BoundedUri, Option<i32>, Vec<lsp_types::Diagnostic>) {
        (self.uri, self.version, self.diagnostics)
    }
}

impl TryFrom<PublishDiagnosticsParams> for DecodedPublish {
    type Error = UriTooLong;

    /// The publish, unless its URI is past [`BoundedUri::MAX_BYTES`].
    fn try_from(params: PublishDiagnosticsParams) -> Result<Self, UriTooLong> {
        let PublishDiagnosticsParams {
            uri,
            diagnostics,
            version,
        } = params;
        Ok(Self {
            uri: BoundedUri::try_from(uri)?,
            version,
            diagnostics,
        })
    }
}

impl LspNotification {
    /// A `publishDiagnostics` for `params`, whose URI the test keeps in bound.
    #[cfg(test)]
    pub(crate) fn publish_for_test(params: PublishDiagnosticsParams) -> Self {
        Self::PublishDiagnostics(
            DecodedPublish::try_from(params).expect("test publish URI is within the bound"),
        )
    }
}

/// The members of `publishDiagnostics` params other than `uri`.
#[derive(Deserialize)]
struct PublishBody {
    diagnostics: Vec<lsp_types::Diagnostic>,
    version: Option<i32>,
}

/// Decodes `publishDiagnostics` params without copying them: the `uri` is
/// moved out first, so a body that fails to decode still names its file. A
/// `uri` past [`BoundedUri::MAX_BYTES`] is unidentified, never cached.
fn decode_publish(params: Option<Value>) -> Result<DecodedPublish, LostPublish> {
    let Some(Value::Object(mut members)) = params else {
        return Err(LostPublish::Unidentified);
    };
    let uri = members
        .remove("uri")
        .as_ref()
        .and_then(BoundedUri::of_value_ref)
        .ok_or(LostPublish::Unidentified)?;
    match serde_json::from_value::<PublishBody>(Value::Object(members)) {
        Ok(PublishBody {
            diagnostics,
            version,
        }) => Ok(DecodedPublish {
            uri,
            version,
            diagnostics,
        }),
        Err(error) => {
            debug!(error = ?error.classify(), "failed to parse publishDiagnostics params");
            Err(LostPublish::File(uri))
        }
    }
}

/// A `$/progress` notification's `value.kind`, decoded from the raw JSON
/// payload (`ProgressParams::value` is `serde_json::Value`; `gen-lsp-types`
/// 0.11.0 has no union type for it).
///
/// Single source of truth for `LspClient::route`, the connection's load window
/// and `bridge::indexing::IndexingTracker::observe_progress`, so they cannot
/// drift apart. `Report` frames feed only the load window; they are neither
/// routed to the lifecycle lane nor read by the tracker. A frame whose `kind`
/// is missing or unrecognized parses to `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressKind {
    /// A `$/progress` frame with `kind: "begin"`.
    Begin,
    /// A `$/progress` frame with `kind: "report"`.
    Report,
    /// A `$/progress` frame with `kind: "end"`.
    End,
}

impl ProgressKind {
    /// Classify a `$/progress` notification's raw `value` payload.
    #[must_use]
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        match value.get("kind").and_then(Value::as_str) {
            Some("begin") => Some(Self::Begin),
            Some("report") => Some(Self::Report),
            Some("end") => Some(Self::End),
            _ => None,
        }
    }
}

/// Custom notification method rust-analyzer uses to report workspace-load
/// progress; requires opting in at `initialize`.
const SERVER_STATUS_METHOD: &str = "experimental/serverStatus";

/// What an `experimental/serverStatus` notification reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatusReading {
    /// `quiescent: false`: indexing is in progress.
    Loading,
    /// `quiescent: true`: the initial workspace load is complete.
    Ready,
}

impl ServerStatusReading {
    /// Reads `method` and `params` as a status report; `None` for another
    /// method or a payload without a boolean `quiescent`.
    #[must_use]
    pub fn from_notification(method: &str, params: Option<&Value>) -> Option<Self> {
        if method != SERVER_STATUS_METHOD {
            return None;
        }
        let quiescent = params?.get("quiescent")?.as_bool()?;
        Some(if quiescent {
            Self::Ready
        } else {
            Self::Loading
        })
    }
}

/// Longest `window/logMessage` text that can be an enumeration marker.
const ENUMERATION_MARKER_MAX_LEN: usize = 4096;

/// How the info lines pyright prints while loading its configuration start.
const CONFIG_LOAD_PREFIXES: [&str; 5] = [
    "No include entries specified; assuming ",
    "Loading configuration file at ",
    "Loading pyproject.toml file at ",
    "Auto-excluding ",
    "Assuming Python version ",
];

/// What an info-level `window/logMessage` says about a project enumeration.
///
/// pyright reports no `$/progress` while it enumerates source files; these log
/// lines are the only signal it gives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnumerationMarker {
    /// A service instance started. This line is printed before the log level
    /// setting applies, so it does not show that later lines will arrive.
    Started,
    /// A configuration file is being reloaded. It restarts the enumeration
    /// of its service, and shows the level lets info lines through.
    Reloaded,
    /// A line printed while loading the configuration, after the log level
    /// applied and before the enumeration: its end will be logged too.
    LevelConfirmed,
    /// The enumeration ended with a count of source files, or none.
    Finished,
}

impl EnumerationMarker {
    /// Reads a log line as a marker; `None` for any other level, text or a
    /// message over 4 KiB.
    #[must_use]
    pub fn from_log(params: &LogMessageParams) -> Option<Self> {
        let message = params.message.as_str();
        if params.kind != lsp_types::MessageType::Info || message.len() > ENUMERATION_MARKER_MAX_LEN
        {
            return None;
        }
        if message.starts_with("Starting service instance \"") {
            return Some(Self::Started);
        }
        if message.starts_with("Reloading configuration file at ") {
            return Some(Self::Reloaded);
        }
        if CONFIG_LOAD_PREFIXES
            .iter()
            .any(|prefix| message.starts_with(prefix))
        {
            return Some(Self::LevelConfirmed);
        }
        if message == "No source files found." || is_source_file_count(message) {
            return Some(Self::Finished);
        }
        None
    }
}

/// Whether `message` is `Found <1-20 digits> source file(s)`.
fn is_source_file_count(message: &str) -> bool {
    let Some(rest) = message.strip_prefix("Found ") else {
        return false;
    };
    let Some((count, noun)) = rest.split_once(' ') else {
        return false;
    };
    (1..=20).contains(&count.len())
        && count.bytes().all(|byte| byte.is_ascii_digit())
        && matches!(noun, "source file" | "source files")
}

/// Hard cap on the number of distinct progress tokens tracked as open for one
/// server.
///
/// 64 is far above any real server's concurrent-operation count. Bounds
/// worst-case memory independent of eviction timing: a server flooding many
/// distinct never-ending tokens would otherwise grow the open set without
/// limit.
pub const PROGRESS_OPEN_CAP: usize = 64;

/// Maximum accepted length, in bytes, of a `ProgressToken::String`; a longer
/// one has its frame rejected outright.
///
/// Without this, [`PROGRESS_OPEN_CAP`] bounds token *count* but not size, as a
/// token string is otherwise bounded only by the transport's 10 MiB
/// `MAX_CONTENT_LENGTH`.
pub const PROGRESS_TOKEN_MAX_LEN: usize = 256;

impl LspNotification {
    /// Parse a notification from method name and params.
    ///
    /// Attempts to deserialize known notification types based on the method name.
    /// Falls back to `Other` variant for unknown methods or deserialization failures.
    ///
    /// # Examples
    ///
    /// ```rust,ignore
    /// use mcpls_core::lsp::types::LspNotification;
    /// use serde_json::json;
    ///
    /// let params = json!({
    ///     "type": 3,
    ///     "message": "Server started"
    /// });
    /// let notification = LspNotification::parse("window/logMessage", Some(params));
    ///
    /// match notification {
    ///     LspNotification::LogMessage(log) => {
    ///         assert_eq!(log.kind, lsp_types::MessageType::Info);
    ///         assert_eq!(log.message, "Server started");
    ///     }
    ///     _ => panic!("Expected LogMessage variant"),
    /// }
    /// ```
    #[must_use]
    pub fn parse(method: &str, params: Option<serde_json::Value>) -> Self {
        match lsp_types::LspNotificationMethod::from(method) {
            lsp_types::LspNotificationMethod::TextDocumentPublishDiagnostics => {
                match decode_publish(params) {
                    Ok(params) => Self::PublishDiagnostics(params),
                    Err(lost) => Self::LostPublish(lost),
                }
            }
            lsp_types::LspNotificationMethod::WindowLogMessage => {
                Self::typed(method, params, Self::LogMessage)
            }
            lsp_types::LspNotificationMethod::WindowShowMessage => {
                Self::typed(method, params, Self::ShowMessage)
            }
            lsp_types::LspNotificationMethod::Progress => {
                Self::typed(method, params, Self::Progress)
            }
            _ => Self::Other {
                method: Cow::Owned(method.to_string()),
                params,
            },
        }
    }

    /// Shared body for the deserialize-or-fallback arms of [`Self::parse`]:
    /// deserializes `params` as `T` and passes it to `wrap`, or falls back to
    /// `Other` (logging why) when `params` is absent or fails to deserialize.
    fn typed<T, F>(method: &str, params: Option<serde_json::Value>, wrap: F) -> Self
    where
        T: serde::de::DeserializeOwned,
        F: FnOnce(T) -> Self,
    {
        if let Some(p) = params {
            match serde_json::from_value(p) {
                Ok(parsed) => return wrap(parsed),
                Err(e) => {
                    debug!(method, error = ?e.classify(), "failed to parse notification params");
                }
            }
        }
        Self::Other {
            method: Cow::Owned(method.to_string()),
            params: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use serde_json::json;

    use super::*;
    use crate::test_support::uri_of_len;

    #[test]
    fn enumeration_markers_are_read_from_info_log_lines_only() {
        use lsp_types::{LogMessageParams, MessageType};

        use super::{ENUMERATION_MARKER_MAX_LEN, EnumerationMarker};

        let read = |kind, message: &str| {
            EnumerationMarker::from_log(&LogMessageParams::new(kind, message.to_owned()))
        };
        let info = |message: &str| read(MessageType::Info, message);
        let started = Some(EnumerationMarker::Started);
        let finished = Some(EnumerationMarker::Finished);

        assert_eq!(info("Starting service instance \"ws\""), started);
        assert_eq!(
            info("Reloading configuration file at /ws/a.json"),
            Some(EnumerationMarker::Reloaded)
        );
        for line in [
            "No include entries specified; assuming /ws",
            "Loading configuration file at /ws/a.json",
            "Loading pyproject.toml file at /ws/pyproject.toml",
            "Auto-excluding **/node_modules",
            "Assuming Python version 3.12",
        ] {
            assert_eq!(
                info(line),
                Some(EnumerationMarker::LevelConfirmed),
                "{line}"
            );
            assert_eq!(read(MessageType::Log, line), None, "{line}");
        }
        assert_eq!(info("No source files found."), finished);
        assert_eq!(info("Found 1 source file"), finished);
        assert_eq!(info("Found 20000 source files"), finished);
        for other in [
            "Searching for source files",
            "Found x source files",
            "Found  source files",
            "Found 3 source files.",
            "Found 123456789012345678901 source files",
        ] {
            assert_eq!(info(other), None, "{other}");
        }
        let long = format!(
            "Reloading configuration file at {}",
            "a".repeat(ENUMERATION_MARKER_MAX_LEN)
        );
        assert_eq!(info(&long), None);
        assert_eq!(read(MessageType::Log, "Found 1 source file"), None);
        assert_eq!(
            read(MessageType::Log, "Starting service instance \"ws\""),
            None
        );
    }

    #[test]
    fn test_reply_carries_exactly_one_of_result_and_error() {
        let id = RequestId::Number(7);
        let ok = JsonRpcReply::new(id.clone(), JsonRpcOutcome::Result(Value::Null));
        let failed = JsonRpcReply::new(
            id,
            JsonRpcOutcome::Error(JsonRpcError::new(
                lsp_types::ErrorCodes::MethodNotFound,
                "x",
            )),
        );

        assert_eq!(
            serde_json::to_value(ok).unwrap(),
            json!({"jsonrpc": "2.0", "id": 7, "result": null})
        );
        assert_eq!(
            serde_json::to_value(failed).unwrap(),
            json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32601, "message": "x"}})
        );
    }

    #[test]
    fn test_request_serialization() {
        let request = JsonRpcRequest {
            jsonrpc: JsonRpcVersion,
            id: RequestId::Number(1),
            method: "textDocument/hover".to_string(),
            params: Some(json!({"key": "value"})),
        };

        let serialized = serde_json::to_string(&request).unwrap();
        assert!(serialized.contains("\"jsonrpc\":\"2.0\""));
        assert!(serialized.contains("\"id\":1"));
        assert!(serialized.contains("\"method\":\"textDocument/hover\""));
    }

    #[test]
    fn test_response_deserialization() {
        let json_str = r#"{"jsonrpc":"2.0","id":1,"result":{"key":"value"}}"#;
        let response: JsonRpcResponse = serde_json::from_str(json_str).unwrap();

        assert_eq!(response.id, RequestId::Number(1));
        assert_matches!(
            response.outcome,
            JsonRpcOutcome::Result(value) if value == json!({"key": "value"})
        );
    }

    #[test]
    fn test_error_response_deserialization() {
        let json_str =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"Invalid Request"}}"#;
        let response: JsonRpcResponse = serde_json::from_str(json_str).unwrap();

        assert_eq!(response.id, RequestId::Number(1));
        let JsonRpcOutcome::Error(error) = response.outcome else {
            panic!("expected an error outcome");
        };
        assert_eq!(error.code, -32600);
        assert_eq!(error.message, "Invalid Request");
    }

    #[test]
    fn test_notification_serialization() {
        let notification = JsonRpcNotification {
            jsonrpc: JsonRpcVersion,
            method: "initialized".to_string(),
            params: None,
        };

        let serialized = serde_json::to_string(&notification).unwrap();
        assert!(serialized.contains("\"jsonrpc\":\"2.0\""));
        assert!(serialized.contains("\"method\":\"initialized\""));
        assert!(!serialized.contains("\"id\""));
    }

    #[test]
    fn test_request_id_types() {
        let num_id = RequestId::Number(42);
        let str_id = RequestId::String("request-1".to_string());

        let num_json = serde_json::to_string(&num_id).unwrap();
        assert_eq!(num_json, "42");

        let str_json = serde_json::to_string(&str_id).unwrap();
        assert_eq!(str_json, "\"request-1\"");

        let parsed_num: RequestId = serde_json::from_str("42").unwrap();
        assert_eq!(parsed_num, RequestId::Number(42));

        let parsed_str: RequestId = serde_json::from_str("\"request-1\"").unwrap();
        assert_eq!(parsed_str, RequestId::String("request-1".to_string()));
    }

    #[test]
    fn test_null_response_deserialization() {
        let json_str = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let response: JsonRpcResponse = serde_json::from_str(json_str).unwrap();

        assert_eq!(response.id, RequestId::Number(1));
        assert_matches!(response.outcome, JsonRpcOutcome::Result(Value::Null));
    }

    #[test]
    fn test_null_vs_missing_result() {
        let null_json = r#"{"jsonrpc":"2.0","id":1,"result":null}"#;
        let null_response: JsonRpcResponse = serde_json::from_str(null_json).unwrap();
        assert_matches!(null_response.outcome, JsonRpcOutcome::Result(Value::Null));

        let missing_json = r#"{"jsonrpc":"2.0","id":1}"#;
        let missing_response: JsonRpcResponse = serde_json::from_str(missing_json).unwrap();
        assert_matches!(
            missing_response.outcome,
            JsonRpcOutcome::Result(Value::Null)
        );
    }

    #[test]
    fn test_response_with_both_result_and_error_keeps_the_error() {
        let both =
            r#"{"jsonrpc":"2.0","id":1,"result":null,"error":{"code":-32801,"message":"x"}}"#;

        let response: JsonRpcResponse = serde_json::from_str(both).unwrap();

        assert_matches!(response.outcome, JsonRpcOutcome::Error(error) if error.code == -32801);
    }

    #[test]
    fn test_response_with_a_null_error_is_a_result() {
        let json_str = r#"{"jsonrpc":"2.0","id":1,"result":3,"error":null}"#;

        let response: JsonRpcResponse = serde_json::from_str(json_str).unwrap();

        assert_matches!(response.outcome, JsonRpcOutcome::Result(value) if value == json!(3));
    }

    #[test]
    fn test_any_other_jsonrpc_version_is_refused() {
        for version in [r#""1.0""#, r#""2""#, "2.0", "null"] {
            let response = format!(r#"{{"jsonrpc":{version},"id":1,"result":null}}"#);
            let request = format!(r#"{{"jsonrpc":{version},"id":1,"method":"m"}}"#);

            assert!(serde_json::from_str::<JsonRpcResponse>(&response).is_err());
            assert!(serde_json::from_str::<JsonRpcRequest>(&request).is_err());
        }
    }

    #[test]
    fn test_log_message_notification_parsing() {
        let params = json!({
            "type": 3,
            "message": "Server started successfully"
        });

        let notification = super::LspNotification::parse("window/logMessage", Some(params));

        match notification {
            super::LspNotification::LogMessage(log) => {
                // lsp_types uses `kind` field with MessageType struct
                assert_eq!(log.kind, lsp_types::MessageType::Info);
                assert_eq!(log.message, "Server started successfully");
            }
            _ => panic!("Expected LogMessage variant"),
        }
    }

    #[test]
    fn test_show_message_notification_parsing() {
        let params = json!({
            "type": 1,
            "message": "Error occurred"
        });

        let notification = super::LspNotification::parse("window/showMessage", Some(params));

        match notification {
            super::LspNotification::ShowMessage(msg) => {
                // lsp_types uses `kind` field with MessageType struct
                assert_eq!(msg.kind, lsp_types::MessageType::Error);
                assert_eq!(msg.message, "Error occurred");
            }
            _ => panic!("Expected ShowMessage variant"),
        }
    }

    #[test]
    fn test_publish_diagnostics_notification_parsing() {
        let params = json!({
            "uri": "file:///test.rs",
            "version": 1,
            "diagnostics": [
                {
                    "range": {
                        "start": {"line": 0, "character": 0},
                        "end": {"line": 0, "character": 5}
                    },
                    "severity": 1,
                    "message": "unused variable"
                }
            ]
        });

        let notification =
            super::LspNotification::parse("textDocument/publishDiagnostics", Some(params));

        match notification {
            super::LspNotification::PublishDiagnostics(diag) => {
                assert_eq!(diag.file_uri().to_string(), "file:///test.rs");
                assert_eq!(diag.version(), Some(1));
                assert_eq!(diag.diagnostics().len(), 1);
                assert_eq!(
                    diag.diagnostics()[0].message,
                    lsp_types::Message::String("unused variable".to_string())
                );
            }
            _ => panic!("Expected PublishDiagnostics variant"),
        }
    }

    #[test]
    fn test_progress_notification_parsing() {
        let params = json!({
            "token": "indexing",
            "value": {"kind": "begin", "title": "Indexing"}
        });

        let notification = super::LspNotification::parse("$/progress", Some(params));

        match notification {
            super::LspNotification::Progress(p) => {
                assert_eq!(p.value.get("kind").and_then(|v| v.as_str()), Some("begin"));
            }
            _ => panic!("Expected Progress variant"),
        }
    }

    #[test]
    fn test_malformed_progress_params() {
        // Missing the mandatory `token` field.
        let malformed_params = json!({"value": {"kind": "begin"}});

        let notification = super::LspNotification::parse("$/progress", Some(malformed_params));

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "$/progress");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant for malformed params"),
        }
    }

    #[test]
    fn test_progress_with_none_params() {
        let notification = super::LspNotification::parse("$/progress", None);

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "$/progress");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant when params is None"),
        }
    }

    #[test]
    fn test_unknown_notification_method() {
        let params = json!({"someKey": "someValue"});

        let notification = super::LspNotification::parse("unknown/method", Some(params.clone()));

        match notification {
            super::LspNotification::Other { method, params: p } => {
                assert_eq!(method, "unknown/method");
                assert_eq!(p, Some(params));
            }
            _ => panic!("Expected Other variant"),
        }
    }

    #[test]
    fn test_notification_with_no_params() {
        let notification = super::LspNotification::parse("some/notification", None);

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "some/notification");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant"),
        }
    }

    #[test]
    fn test_malformed_log_message_params() {
        let malformed_params = json!({
            "invalidField": "value"
        });

        let notification =
            super::LspNotification::parse("window/logMessage", Some(malformed_params));

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "window/logMessage");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant for malformed params"),
        }
    }

    #[test]
    fn test_malformed_show_message_params() {
        let malformed_params = json!({
            "type": "not_a_number",
            "message": "test"
        });

        let notification =
            super::LspNotification::parse("window/showMessage", Some(malformed_params));

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "window/showMessage");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant for malformed params"),
        }
    }

    #[test]
    fn test_malformed_publish_diagnostics_params() {
        let malformed_params = json!({
            "uri": 123,
            "diagnostics": "not_an_array"
        });

        let notification = super::LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(malformed_params),
        );

        assert_matches!(
            notification,
            super::LspNotification::LostPublish(LostPublish::Unidentified)
        );
    }

    #[test]
    fn test_publish_with_an_undecodable_body_still_names_its_file() {
        let notification = super::LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(json!({"uri": "file:///a.rs", "diagnostics": "not_an_array"})),
        );

        assert_matches!(
            notification,
            super::LspNotification::LostPublish(LostPublish::File(uri)) if uri.uri().as_ref() == "file:///a.rs"
        );
    }

    fn publish_params_with_uri_of(bytes: usize) -> Value {
        let uri = uri_of_len(bytes);
        json!({"uri": AsRef::<str>::as_ref(&uri), "diagnostics": []})
    }

    #[test]
    fn test_publish_uri_at_the_bound_decodes_and_one_past_it_is_unidentified() {
        let at = super::LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(publish_params_with_uri_of(BoundedUri::MAX_BYTES)),
        );
        assert_matches!(at, super::LspNotification::PublishDiagnostics(_));

        let over = super::LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(publish_params_with_uri_of(BoundedUri::MAX_BYTES + 1)),
        );
        assert_matches!(
            over,
            super::LspNotification::LostPublish(LostPublish::Unidentified)
        );
    }

    #[test]
    fn test_lost_publish_of_params_agrees_with_decode_on_the_uri() {
        let cases = [
            publish_params_with_uri_of(BoundedUri::MAX_BYTES),
            publish_params_with_uri_of(BoundedUri::MAX_BYTES + 1),
            json!({"uri": 7, "diagnostics": "x"}),
            json!({"diagnostics": "x"}),
            json!({"uri": "file:///a.rs", "diagnostics": "x"}),
        ];
        for params in cases {
            let lost = LostPublish::of_params(Some(&params));
            let decoded = super::decode_publish(Some(params));
            match decoded {
                Ok(_) => assert_matches!(lost, LostPublish::File(_)),
                Err(expected) => assert_eq!(lost, expected),
            }
        }
    }

    #[test]
    fn test_decoded_publish_refuses_a_uri_past_the_bound() {
        let params = |bytes| PublishDiagnosticsParams {
            uri: uri_of_len(bytes),
            diagnostics: Vec::new(),
            version: None,
        };
        assert!(DecodedPublish::try_from(params(BoundedUri::MAX_BYTES)).is_ok());
        assert_eq!(
            DecodedPublish::try_from(params(BoundedUri::MAX_BYTES + 1)).unwrap_err(),
            UriTooLong {
                bytes: BoundedUri::MAX_BYTES + 1
            }
        );
    }

    #[test]
    fn test_publish_params_that_are_not_an_object_are_unidentified() {
        for params in [json!([]), json!("s"), json!(null), json!(7)] {
            let notification =
                super::LspNotification::parse("textDocument/publishDiagnostics", Some(params));

            assert_matches!(
                notification,
                super::LspNotification::LostPublish(LostPublish::Unidentified)
            );
        }
    }

    #[test]
    fn test_publish_decodes_all_fields_without_the_uri_member_in_the_body() {
        let notification = super::LspNotification::parse(
            "textDocument/publishDiagnostics",
            Some(json!({"uri": "file:///a.rs", "version": 3, "diagnostics": []})),
        );

        let super::LspNotification::PublishDiagnostics(publish) = notification else {
            panic!("expected a decoded publish");
        };
        assert_eq!(publish.file_uri().as_ref(), "file:///a.rs");
        assert_eq!(publish.version(), Some(3));
        assert_eq!(publish.diagnostics(), []);
    }

    #[test]
    fn test_log_message_with_none_params() {
        let notification = super::LspNotification::parse("window/logMessage", None);

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "window/logMessage");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant when params is None"),
        }
    }

    #[test]
    fn test_show_message_with_none_params() {
        let notification = super::LspNotification::parse("window/showMessage", None);

        match notification {
            super::LspNotification::Other { method, params } => {
                assert_eq!(method, "window/showMessage");
                assert!(params.is_none());
            }
            _ => panic!("Expected Other variant when params is None"),
        }
    }

    #[test]
    fn test_publish_diagnostics_with_none_params() {
        let notification = super::LspNotification::parse("textDocument/publishDiagnostics", None);

        assert_matches!(
            notification,
            super::LspNotification::LostPublish(LostPublish::Unidentified)
        );
    }
}
