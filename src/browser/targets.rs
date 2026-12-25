//! Owned by Phase 5 Agent B (Tab & CDP target identity enumeration and selection).

use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserTab, BrowserTarget, BrowserTargetIdentity, CdpTransport, extract_origin,
};
use crate::execution::cancellation::TaskToken;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTargetInfo {
    target_id: String,
    #[serde(rename = "type")]
    target_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    attached: bool,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    incognito: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetTargetsResponse {
    #[serde(default)]
    target_infos: Vec<RawTargetInfo>,
}

/// Manages CDP target/tab enumeration, session attachment, selection, and identity verification.
#[derive(Clone)]
pub struct BrowserTargetManager {
    transport: Arc<dyn CdpTransport>,
}

impl std::fmt::Debug for BrowserTargetManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserTargetManager")
            .field("connection_state", &self.transport.connection_state())
            .field("ws_endpoint", &self.transport.ws_endpoint())
            .finish()
    }
}

impl BrowserTargetManager {
    pub fn new(transport: Arc<dyn CdpTransport>) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &Arc<dyn CdpTransport> {
        &self.transport
    }

    /// Lists active Chromium page/tab targets via CDP `Target.getTargets`, filtering non-page targets.
    pub async fn list_targets(
        &self,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<Vec<BrowserTarget>, BrowserError> {
        let raw = self
            .transport
            .send_command(
                None,
                "Target.getTargets",
                serde_json::json!({}),
                token,
                timeout,
            )
            .await?;

        let parsed: GetTargetsResponse =
            serde_json::from_value(raw).map_err(|err| BrowserError::ProtocolError {
                method: "Target.getTargets".to_string(),
                code: -32603,
                message: format!("invalid Target.getTargets response: {err}"),
            })?;

        let targets = parsed
            .target_infos
            .into_iter()
            .filter(|info| is_page_target(&info.target_type, &info.url))
            .map(|info| {
                let origin = extract_origin(&info.url);
                BrowserTarget {
                    identity: BrowserTargetIdentity {
                        target_id: info.target_id,
                        session_id: None,
                        origin,
                        url: info.url,
                        title: info.title,
                    },
                    target_type: info.target_type,
                    attached: info.attached,
                    active: info.active,
                    incognito: info.incognito,
                }
            })
            .collect();

        Ok(targets)
    }

    /// Lists open browser tabs, marking `active = true` when `tab_id` matches `active_target_id`.
    pub async fn list_tabs(
        &self,
        active_target_id: Option<&str>,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<Vec<BrowserTab>, BrowserError> {
        let targets = self.list_targets(token, timeout).await?;
        let tabs = targets
            .into_iter()
            .map(|target| {
                let active = active_target_id
                    .is_some_and(|expected_id| expected_id == target.identity.target_id);
                BrowserTab {
                    tab_id: target.identity.target_id,
                    session_id: target.identity.session_id,
                    title: target.identity.title,
                    url: target.identity.url,
                    origin: target.identity.origin,
                    active,
                    incognito: target.incognito,
                }
            })
            .collect();
        Ok(tabs)
    }

    /// Attaches a flattened CDP session to `target_id` via `Target.attachToTarget` and returns `sessionId`.
    pub async fn attach_to_target(
        &self,
        target_id: &str,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<String, BrowserError> {
        let trimmed = target_id.trim();
        if trimmed.is_empty() {
            return Err(BrowserError::TargetNotFound(
                "cannot attach to empty target_id".to_string(),
            ));
        }

        let res = self
            .transport
            .send_command(
                None,
                "Target.attachToTarget",
                serde_json::json!({
                    "targetId": trimmed,
                    "flatten": true,
                }),
                token,
                timeout,
            )
            .await
            .map_err(|err| map_attach_error(trimmed, err))?;

        let session_id = res
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| BrowserError::ProtocolError {
                method: "Target.attachToTarget".to_string(),
                code: -32603,
                message: format!("missing sessionId when attaching to target '{trimmed}'"),
            })?;

        Ok(session_id.to_string())
    }

    /// Selects a single tab matching `query` by exact `tab_id`, case-insensitive title substring,
    /// or URL substring; fails cleanly with `TargetNotFound` when 0 or >1 tabs match.
    pub async fn select_active_tab(
        &self,
        query: &str,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<BrowserTab, BrowserError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Err(BrowserError::TargetNotFound(
                "tab selection query must not be empty".to_string(),
            ));
        }

        let tabs = self.list_tabs(None, token, timeout).await?;

        // Exact target/tab ID takes immediate precedence.
        if let Some(mut exact) = tabs.iter().find(|t| t.tab_id == trimmed).cloned() {
            exact.active = true;
            return Ok(exact);
        }

        let needle = trimmed.to_ascii_lowercase();
        let mut matches: Vec<BrowserTab> = tabs
            .iter()
            .filter(|tab| {
                tab.title.to_ascii_lowercase().contains(&needle)
                    || tab.url.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect();

        if matches.is_empty() {
            matches = match_tabs_by_tokens(&tabs, &needle);
        }

        match matches.len() {
            0 => Err(BrowserError::TargetNotFound(format!(
                "no open browser tab matching '{trimmed}'"
            ))),
            1 => {
                let mut selected = matches.pop().expect("len == 1");
                selected.active = true;
                Ok(selected)
            }
            count => {
                let summary = matches
                    .iter()
                    .take(5)
                    .map(|tab| format!("'{}' ({})", tab.title, tab.url))
                    .collect::<Vec<_>>()
                    .join("; ");
                Err(BrowserError::TargetNotFound(format!(
                    "ambiguous tab query '{trimmed}' matched {count} tabs: {summary}"
                )))
            }
        }
    }

    /// Verifies that `actual` still matches `expected` without tab switch, target closure,
    /// cross-origin change, or unexpected navigation.
    pub fn verify_target_identity(
        &self,
        expected: &BrowserTargetIdentity,
        actual: &BrowserTargetIdentity,
    ) -> Result<(), BrowserError> {
        verify_target_identity(expected, actual)
    }

    /// Queries live targets via `Target.getTargets`, verifies `expected` is still open and valid,
    /// and returns the full matching `BrowserTarget` metadata (including `incognito`).
    pub async fn verify_target_live_with_meta(
        &self,
        expected: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<BrowserTarget, BrowserError> {
        let targets = self.list_targets(token, timeout).await?;
        let Some(found) = targets
            .into_iter()
            .find(|t| t.identity.target_id == expected.target_id)
        else {
            return Err(BrowserError::TargetClosed(expected.target_id.clone()));
        };

        verify_target_identity(expected, &found.identity)?;
        Ok(found)
    }

    /// Queries live targets via `Target.getTargets` and verifies `expected` is still open and valid.
    pub async fn verify_target_live(
        &self,
        expected: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<BrowserTargetIdentity, BrowserError> {
        Ok(self
            .verify_target_live_with_meta(expected, token, timeout)
            .await?
            .identity)
    }
}

/// Validates target identity invariants before or during browser interaction.
/// Detects `TargetClosed`, `TabMismatch`, `CrossOriginBlocked`, and `UnexpectedNavigation`.
pub fn verify_target_identity(
    expected: &BrowserTargetIdentity,
    actual: &BrowserTargetIdentity,
) -> Result<(), BrowserError> {
    if actual.target_id.trim().is_empty() {
        return Err(BrowserError::TargetClosed(expected.target_id.clone()));
    }

    if actual.target_id != expected.target_id {
        return Err(BrowserError::TabMismatch {
            expected_tab: expected.target_id.clone(),
            actual_tab: actual.target_id.clone(),
        });
    }

    if let (Some(exp_sid), Some(act_sid)) = (&expected.session_id, &actual.session_id)
        && exp_sid != act_sid
    {
        return Err(BrowserError::TargetClosed(expected.target_id.clone()));
    }

    let expected_origin = effective_origin(expected);
    let actual_origin = effective_origin(actual);
    if !expected_origin.is_empty() && !actual_origin.is_empty() && expected_origin != actual_origin
    {
        return Err(BrowserError::CrossOriginBlocked {
            expected_origin,
            actual_origin,
        });
    }

    if !expected.url.is_empty() && actual.url != expected.url {
        return Err(BrowserError::UnexpectedNavigation {
            expected_url: expected.url.clone(),
            actual_url: actual.url.clone(),
        });
    }

    Ok(())
}

fn effective_origin(identity: &BrowserTargetIdentity) -> String {
    if !identity.origin.trim().is_empty() {
        identity.origin.trim().to_string()
    } else {
        extract_origin(&identity.url)
    }
}

fn match_tabs_by_tokens(tabs: &[BrowserTab], needle: &str) -> Vec<BrowserTab> {
    const GENERIC_TAB_WORDS: &[&str] = &[
        "the", "a", "an", "my", "this", "that", "tab", "page", "site", "website",
    ];
    const DOC_QUALIFIERS: &[&str] = &["documentation", "docs", "doc"];

    let all_tokens: Vec<String> = needle
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    if all_tokens.is_empty() {
        return Vec::new();
    }

    let core_tokens: Vec<&str> = all_tokens
        .iter()
        .map(String::as_str)
        .filter(|t| !GENERIC_TAB_WORDS.contains(t) && !DOC_QUALIFIERS.contains(t))
        .collect();
    let required: Vec<&str> = if core_tokens.is_empty() {
        all_tokens
            .iter()
            .map(String::as_str)
            .filter(|t| !GENERIC_TAB_WORDS.contains(t))
            .collect()
    } else {
        core_tokens
    };
    if required.is_empty() {
        return Vec::new();
    }

    let token_in_hay = |tok: &str, hay_lower: &str| -> bool {
        if tok.len() <= 2 {
            hay_lower
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| w == tok)
        } else {
            hay_lower.contains(tok)
        }
    };

    let matched: Vec<BrowserTab> = tabs
        .iter()
        .filter(|tab| {
            let hay = format!(
                "{} {}",
                tab.title.to_ascii_lowercase(),
                tab.url.to_ascii_lowercase()
            );
            required.iter().all(|tok| token_in_hay(tok, &hay))
        })
        .cloned()
        .collect();

    if matched.len() > 1
        && all_tokens
            .iter()
            .any(|t| DOC_QUALIFIERS.contains(&t.as_str()))
    {
        let doc_filtered: Vec<BrowserTab> = matched
            .iter()
            .filter(|tab| {
                let hay = format!(
                    "{} {}",
                    tab.title.to_ascii_lowercase(),
                    tab.url.to_ascii_lowercase()
                );
                [
                    "documentation",
                    "docs",
                    "/doc",
                    "/learn",
                    "/reference",
                    "/guide",
                    "/manual",
                ]
                .iter()
                .any(|q| hay.contains(q))
            })
            .cloned()
            .collect();
        if !doc_filtered.is_empty() {
            return doc_filtered;
        }
    }

    matched
}

fn is_page_target(target_type: &str, url: &str) -> bool {
    target_type == "page" && !url.trim().to_ascii_lowercase().starts_with("devtools://")
}

fn map_attach_error(target_id: &str, err: BrowserError) -> BrowserError {
    if let BrowserError::ProtocolError { ref message, .. } = err {
        let lower = message.to_ascii_lowercase();
        if lower.contains("no target with given id") || lower.contains("not found") {
            return BrowserError::TargetNotFound(target_id.to_string());
        }
    }
    err
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::MockCdpTransport;
    use crate::execution::cancellation::CancellationController;

    fn sample_targets_payload() -> serde_json::Value {
        serde_json::json!({
            "targetInfos": [
                {
                    "targetId": "page-1",
                    "type": "page",
                    "title": "Rust Programming Language",
                    "url": "https://www.rust-lang.org/learn",
                    "attached": false
                },
                {
                    "targetId": "sw-1",
                    "type": "service_worker",
                    "title": "Service Worker",
                    "url": "https://www.rust-lang.org/sw.js",
                    "attached": false
                },
                {
                    "targetId": "devtools-1",
                    "type": "page",
                    "title": "DevTools",
                    "url": "devtools://devtools/bundled/inspector.html",
                    "attached": true
                },
                {
                    "targetId": "page-2",
                    "type": "page",
                    "title": "Gmail - Inbox",
                    "url": "https://mail.google.com/mail/u/0/#inbox",
                    "attached": true
                },
                {
                    "targetId": "page-3",
                    "type": "page",
                    "title": "Gmail - Sent",
                    "url": "https://mail.google.com/mail/u/0/#sent",
                    "attached": false
                }
            ]
        })
    }

    #[tokio::test]
    async fn lists_only_page_targets_and_extracts_origins() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));

        let manager = BrowserTargetManager::new(transport.clone());
        let targets = manager
            .list_targets(None, Duration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].identity.target_id, "page-1");
        assert_eq!(targets[0].identity.origin, "https://www.rust-lang.org");
        assert_eq!(targets[1].identity.target_id, "page-2");
        assert_eq!(targets[1].identity.origin, "https://mail.google.com");
        assert!(targets[1].attached);
        assert_eq!(targets[2].identity.target_id, "page-3");

        let cmds = transport.take_commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].0, None);
        assert_eq!(cmds[0].1, "Target.getTargets");
    }

    #[tokio::test]
    async fn lists_tabs_with_active_target_marked() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));

        let manager = BrowserTargetManager::new(transport);
        let tabs = manager
            .list_tabs(Some("page-2"), None, Duration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(tabs.len(), 3);
        assert!(!tabs[0].active);
        assert!(tabs[1].active);
        assert_eq!(tabs[1].tab_id, "page-2");
        assert!(!tabs[2].active);
    }

    #[tokio::test]
    async fn attaches_to_target_with_flatten_true_and_handles_missing_target() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response(
            "Target.attachToTarget",
            Ok(serde_json::json!({ "sessionId": "cdp-sess-99" })),
        );

        let manager = BrowserTargetManager::new(transport.clone());
        let sid = manager
            .attach_to_target("page-1", None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(sid, "cdp-sess-99");

        let cmds = transport.take_commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].1, "Target.attachToTarget");
        assert_eq!(
            cmds[0].2,
            serde_json::json!({ "targetId": "page-1", "flatten": true })
        );

        transport.push_response(
            "Target.attachToTarget",
            Err(BrowserError::ProtocolError {
                method: "Target.attachToTarget".to_string(),
                code: -32000,
                message: "No target with given id found".to_string(),
            }),
        );
        let err = manager
            .attach_to_target("missing-id", None, Duration::from_secs(2))
            .await
            .expect_err("missing target should return TargetNotFound");
        assert!(matches!(err, BrowserError::TargetNotFound(ref id) if id == "missing-id"));
    }

    #[tokio::test]
    async fn selects_active_tab_by_id_title_or_url_and_reports_ambiguous_or_missing() {
        let transport = Arc::new(MockCdpTransport::new());
        let manager = BrowserTargetManager::new(transport.clone());

        // Match by exact tab_id
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let by_id = manager
            .select_active_tab("page-3", None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(by_id.tab_id, "page-3");
        assert!(by_id.active);

        // Match by title substring (case-insensitive)
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let by_title = manager
            .select_active_tab("rust programming", None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(by_title.tab_id, "page-1");

        // Match by URL substring
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let by_url = manager
            .select_active_tab("#sent", None, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(by_url.tab_id, "page-3");

        // Ambiguous substring matching multiple tabs
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let amb_err = manager
            .select_active_tab("gmail", None, Duration::from_secs(2))
            .await
            .expect_err("ambiguous tab match must fail cleanly");
        assert!(
            matches!(amb_err, BrowserError::TargetNotFound(ref msg) if msg.contains("ambiguous") && msg.contains("2 tabs"))
        );

        // Zero matches
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let none_err = manager
            .select_active_tab("nonexistent-site", None, Duration::from_secs(2))
            .await
            .expect_err("0 matches must return TargetNotFound");
        assert!(matches!(none_err, BrowserError::TargetNotFound(_)));
    }

    #[test]
    fn verifies_target_identity_and_detects_closure_mismatch_origin_and_navigation() {
        let expected = BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: Some("sess-1".to_string()),
            origin: "https://example.com".to_string(),
            url: "https://example.com/form".to_string(),
            title: "Example Form".to_string(),
        };

        // Exact match (even if actual omits session_id, as Target.getTargets does)
        let actual_ok = BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: None,
            origin: "https://example.com".to_string(),
            url: "https://example.com/form".to_string(),
            title: "Example Form".to_string(),
        };
        assert!(verify_target_identity(&expected, &actual_ok).is_ok());

        // TargetClosed when actual target_id is empty or session_id changed
        let actual_empty_id = BrowserTargetIdentity {
            target_id: String::new(),
            ..actual_ok.clone()
        };
        assert!(matches!(
            verify_target_identity(&expected, &actual_empty_id),
            Err(BrowserError::TargetClosed(ref id)) if id == "tab-1"
        ));

        let actual_replaced_session = BrowserTargetIdentity {
            session_id: Some("sess-2".to_string()),
            ..actual_ok.clone()
        };
        assert!(matches!(
            verify_target_identity(&expected, &actual_replaced_session),
            Err(BrowserError::TargetClosed(ref id)) if id == "tab-1"
        ));

        // TabMismatch when target_id switched
        let actual_wrong_tab = BrowserTargetIdentity {
            target_id: "tab-2".to_string(),
            ..actual_ok.clone()
        };
        assert!(matches!(
            verify_target_identity(&expected, &actual_wrong_tab),
            Err(BrowserError::TabMismatch { .. })
        ));

        // CrossOriginBlocked when origin changed
        let actual_cross_origin = BrowserTargetIdentity {
            origin: "https://evil.example.net".to_string(),
            url: "https://evil.example.net/phish".to_string(),
            ..actual_ok.clone()
        };
        assert!(matches!(
            verify_target_identity(&expected, &actual_cross_origin),
            Err(BrowserError::CrossOriginBlocked { .. })
        ));

        // UnexpectedNavigation when same-origin URL changed
        let actual_navigated = BrowserTargetIdentity {
            url: "https://example.com/other".to_string(),
            ..actual_ok
        };
        assert!(matches!(
            verify_target_identity(&expected, &actual_navigated),
            Err(BrowserError::UnexpectedNavigation { .. })
        ));
    }

    #[tokio::test]
    async fn verify_target_live_detects_closed_tab_and_honors_stale_token() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response("Target.getTargets", Ok(sample_targets_payload()));
        let manager = BrowserTargetManager::new(transport.clone());

        let missing_target = BrowserTargetIdentity {
            target_id: "closed-tab-99".to_string(),
            session_id: None,
            origin: "https://example.com".to_string(),
            url: "https://example.com/".to_string(),
            title: "Gone".to_string(),
        };
        let err = manager
            .verify_target_live(&missing_target, None, Duration::from_secs(2))
            .await
            .expect_err("absent target must return TargetClosed");
        assert!(matches!(err, BrowserError::TargetClosed(ref id) if id == "closed-tab-99"));

        let controller = CancellationController::new();
        let token = controller.begin_task(None);
        controller.cancel_active("cancelled");
        let cancel_err = manager
            .list_targets(Some(&token), Duration::from_secs(2))
            .await
            .expect_err("stale token must cancel Target.getTargets");
        assert!(matches!(cancel_err, BrowserError::Cancelled(_)));
    }

    #[tokio::test]
    async fn select_active_tab_matches_react_documentation_tab_and_preserves_ambiguity() {
        let transport = Arc::new(MockCdpTransport::new());
        transport.push_response(
            "Target.getTargets",
            Ok(serde_json::json!({
                "targetInfos": [
                    {
                        "targetId": "t-react",
                        "type": "page",
                        "title": "Quick Start – React",
                        "url": "https://react.dev/learn",
                        "attached": false
                    },
                    {
                        "targetId": "t-github",
                        "type": "page",
                        "title": "GitHub",
                        "url": "https://github.com/",
                        "attached": false
                    },
                    {
                        "targetId": "t-google",
                        "type": "page",
                        "title": "Google",
                        "url": "https://www.google.com/",
                        "attached": true
                    }
                ]
            })),
        );
        let manager = BrowserTargetManager::new(transport.clone());
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let react_tab = manager
            .select_active_tab("React documentation", Some(&token), Duration::from_secs(2))
            .await
            .expect("should match React docs tab across Quick Start - React / react.dev/learn");
        assert_eq!(react_tab.tab_id, "t-react");
        assert!(react_tab.active);

        // Two equally matching React tabs without disambiguator must still fail with ambiguity.
        transport.push_response(
            "Target.getTargets",
            Ok(serde_json::json!({
                "targetInfos": [
                    {
                        "targetId": "t-react-1",
                        "type": "page",
                        "title": "React Blog",
                        "url": "https://react.dev/blog",
                        "attached": false
                    },
                    {
                        "targetId": "t-react-2",
                        "type": "page",
                        "title": "React Community",
                        "url": "https://react.dev/community",
                        "attached": false
                    }
                ]
            })),
        );
        let err = manager
            .select_active_tab("React", Some(&token), Duration::from_secs(2))
            .await
            .expect_err("multiple React tabs without qualifier must stay ambiguous");
        assert!(matches!(err, BrowserError::TargetNotFound(_)));
    }
}
