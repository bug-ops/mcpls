//! Bounds the one request text `rmcp` echoes before a handler sees it (#1033).
//!
//! `rmcp` rejects a `skills/get` URI that does not name a `SKILL.md` with the
//! whole URI in the error message, so the URI is shortened before `rmcp` reads
//! it. Stdio wraps the server in [`BoundedEchoService`]; the HTTP service
//! accepts only a `ServerHandler`, so the HTTP transport applies
//! [`bounded_skill_uri`] to the request body instead.

use std::borrow::Cow;

use rmcp::model::{ClientNotification, ClientRequest, ProtocolVersion, skill_name_from_uri};
use rmcp::service::{NotificationContext, RequestContext, Service, ServiceRole};
use rmcp::{ErrorData as McpError, RoleServer};

use crate::util::{MAX_ECHOED_NAME_BYTES, escape_bounded};

/// Stands in for a URI whose bounded spelling would name a `SKILL.md`.
const UNSPELLABLE_URI: &str = "(unprintable uri)";

/// The replacement for a `skills/get` URI that `rmcp` would refuse and echo,
/// or `None` for a URI that names a `SKILL.md`.
///
/// The replacement is escaped and bounded, and still does not name a
/// `SKILL.md`, so `rmcp` refuses it as it would the original.
pub fn bounded_skill_uri(uri: &str) -> Option<String> {
    if skill_name_from_uri(uri).is_some() {
        return None;
    }
    let bounded = escape_bounded(uri, MAX_ECHOED_NAME_BYTES);
    Some(if skill_name_from_uri(&bounded).is_some() {
        UNSPELLABLE_URI.to_owned()
    } else {
        bounded
    })
}

/// A server whose `skills/get` refusals cannot echo an unbounded URI.
///
/// Every [`Service`] method is delegated; only the URI of a refused
/// `skills/get` is replaced, so all of the inner service's checks keep their
/// precedence.
pub struct BoundedEchoService<S> {
    inner: S,
}

impl<S: Service<RoleServer>> BoundedEchoService<S> {
    /// Wraps `inner`.
    pub const fn new(inner: S) -> Self {
        Self { inner }
    }
}

impl<S: Service<RoleServer>> Service<RoleServer> for BoundedEchoService<S> {
    async fn handle_request(
        &self,
        mut request: ClientRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<<RoleServer as ServiceRole>::Resp, McpError> {
        if let ClientRequest::GetSkillRequest(get_skill) = &mut request
            && let Some(uri) = bounded_skill_uri(&get_skill.params.uri)
        {
            get_skill.params.uri = uri;
        }
        self.inner.handle_request(request, context).await
    }

    async fn handle_notification(
        &self,
        notification: ClientNotification,
        context: NotificationContext<RoleServer>,
    ) -> Result<(), McpError> {
        self.inner.handle_notification(notification, context).await
    }

    fn get_info(&self) -> <RoleServer as ServiceRole>::Info {
        self.inner.get_info()
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        self.inner.supported_protocol_versions()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rmcp::ServiceExt as _;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::Mutex;

    use super::*;
    use crate::bridge::{NotificationCache, Translator, WorkspaceRoots};
    use crate::config::McpConfig;
    use crate::mcp::{McplsServer, SubscriptionRegistry};

    fn server() -> McplsServer {
        McplsServer::new(
            Translator::builder().build(),
            Arc::new(Mutex::new(NotificationCache::new())),
            WorkspaceRoots::default(),
            SubscriptionRegistry::new(),
            crate::ProjectConfigStatus::NotIgnored,
            McpConfig::default(),
        )
    }

    /// The responses to `requests`, sent one at a time after the handshake that
    /// asks for `protocol_version`; the first response is `initialize`'s.
    async fn exchange<S: Service<RoleServer>>(
        service: S,
        protocol_version: &str,
        requests: &[Value],
    ) -> Vec<Value> {
        let (client, served) = tokio::io::duplex(1 << 20);
        let serving = tokio::spawn(async move {
            if let Ok(running) = service.serve(served).await {
                running.waiting().await.ok();
            }
        });
        let (read, mut write) = tokio::io::split(client);
        let mut lines = BufReader::new(read).lines();
        let initialize = json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {
                "protocolVersion": protocol_version,
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            },
        });
        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});

        let mut responses = Vec::new();
        for (index, message) in std::iter::once(&initialize).chain(requests).enumerate() {
            write
                .write_all(format!("{message}\n").as_bytes())
                .await
                .unwrap();
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            responses.push(serde_json::from_str(&line).unwrap());
            if index == 0 {
                write
                    .write_all(format!("{initialized}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
        serving.abort();
        responses
    }

    fn skills_get(uri: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "method": "skills/get", "params": {"uri": uri}})
    }

    #[test]
    fn test_bounded_skill_uri_leaves_a_skill_md_uri_alone() {
        assert_eq!(bounded_skill_uri("skill://a/b/SKILL.md"), None);
        let long = format!("skill://{}/SKILL.md", "a".repeat(10_000));
        assert_eq!(bounded_skill_uri(&long), None);
    }

    #[test]
    fn test_bounded_skill_uri_stays_bounded_and_not_a_skill_md_uri() {
        let invalid = [
            format!("skill://x/{}", "a".repeat(100_000)),
            format!("skill://x/{}/SKILL.md?q", "\u{202e}".repeat(100_000)),
            format!("{}\n/SKILL.md#f", "é".repeat(1000)),
            "skill://x//SKILL.md".to_string(),
        ];
        for uri in invalid {
            let bounded = bounded_skill_uri(&uri).unwrap();

            assert!(bounded.len() <= MAX_ECHOED_NAME_BYTES + crate::util::TRUNCATION_MARKER.len());
            assert_eq!(skill_name_from_uri(&bounded), None, "{bounded}");
        }
    }

    #[tokio::test]
    async fn test_a_refused_skills_get_has_a_bounded_error() {
        let uri = format!("skill://x/{}", "a".repeat(100_000));

        let responses = exchange(
            BoundedEchoService::new(server()),
            "2025-11-25",
            &[skills_get(&uri)],
        )
        .await;

        let error = &responses[1]["error"];
        assert_eq!(error["code"], json!(-32602));
        let message = error["message"].as_str().unwrap();
        assert!(message.ends_with(" is not the uri of a SKILL.md"));
        assert!(message.len() <= 2 * MAX_ECHOED_NAME_BYTES + 40);
    }

    /// Negotiation and a served `SKILL.md` answer exactly as without the wrapper.
    #[tokio::test]
    async fn test_the_wrapper_changes_nothing_else() {
        let requests = [
            skills_get(crate::mcp::usage_skill::SKILL_URI),
            skills_get("skill://unknown/SKILL.md"),
        ];

        for protocol_version in ["2024-11-05", "2025-11-25", "1999-01-01"] {
            let wrapped = exchange(
                BoundedEchoService::new(server()),
                protocol_version,
                &requests,
            )
            .await;
            let plain = exchange(server(), protocol_version, &requests).await;

            assert_eq!(wrapped, plain, "{protocol_version}");
        }
    }

    #[test]
    fn test_info_and_versions_are_delegated() {
        let wrapped = BoundedEchoService::new(server());

        assert_eq!(
            serde_json::to_value(Service::get_info(&wrapped)).unwrap(),
            serde_json::to_value(Service::get_info(&server())).unwrap()
        );
        assert_eq!(
            Service::supported_protocol_versions(&wrapped),
            Service::supported_protocol_versions(&server())
        );
    }
}
