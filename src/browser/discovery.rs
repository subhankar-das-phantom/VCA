//! Owned by Phase 5 Agent D (CDP Accessibility + DOM semantic element discovery & validation).

use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserElement, BrowserElementHint, BrowserElementRole, BrowserTargetIdentity, CdpTransport,
    extract_origin,
};
use crate::execution::cancellation::TaskToken;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

/// Semantic element discovery, disambiguation, revalidation, and safe page text extraction
/// strictly over CDP `Accessibility` + `DOM` domains (never `Runtime.evaluate` / `Runtime.callFunctionOn`).
#[derive(Clone)]
pub struct BrowserElementDiscovery {
    transport: Arc<dyn CdpTransport>,
}

impl BrowserElementDiscovery {
    pub fn new(transport: Arc<dyn CdpTransport>) -> Self {
        Self { transport }
    }

    pub fn transport(&self) -> &Arc<dyn CdpTransport> {
        &self.transport
    }

    /// Discovers interactive elements in the target document using `Accessibility.getFullAXTree`
    /// enriched by `DOM.getDocument`, `DOM.describeNode`, and `DOM.getBoxModel`.
    pub async fn discover_elements(
        &self,
        session_id: Option<&str>,
        target: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<Vec<BrowserElement>, BrowserError> {
        discover_elements_with_transport(
            self.transport.as_ref(),
            session_id,
            target,
            token,
            timeout,
        )
        .await
    }

    /// Discovers elements and deterministically resolves a single unambiguous interactable element.
    pub async fn resolve_element(
        &self,
        session_id: Option<&str>,
        hint: &BrowserElementHint,
        expected_target: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<BrowserElement, BrowserError> {
        let elements = discover_elements_for_hint_with_transport(
            self.transport.as_ref(),
            session_id,
            expected_target,
            Some(hint),
            token,
            timeout,
        )
        .await?;
        resolve_elements(&elements, hint, expected_target)
    }

    /// Revalidates a previously discovered element immediately prior to interaction.
    pub async fn revalidate_element(
        &self,
        session_id: Option<&str>,
        element: &BrowserElement,
        expected_target: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<BrowserElement, BrowserError> {
        revalidate_element(
            self.transport.as_ref(),
            session_id,
            element,
            expected_target,
            token,
            timeout,
        )
        .await
    }

    /// Extracts visible page text strictly from `Accessibility.getFullAXTree`, bounded to `max_chars`.
    pub async fn read_page_text(
        &self,
        session_id: Option<&str>,
        max_chars: usize,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<String, BrowserError> {
        read_page_text(
            self.transport.as_ref(),
            session_id,
            max_chars,
            token,
            timeout,
        )
        .await
    }

    /// Resolves a semantic hint against an already-discovered slice of elements.
    pub fn resolve_elements(
        elements: &[BrowserElement],
        hint: &BrowserElementHint,
        expected_target: &BrowserTargetIdentity,
    ) -> Result<BrowserElement, BrowserError> {
        resolve_elements(elements, hint, expected_target)
    }

    /// Extracts primary organic search-result links from the active page via CDP
    /// `Accessibility` + `DOM` domains (never `Runtime.evaluate`), prioritizing
    /// heading-associated external links and filtering out navbar/header/footer chrome.
    pub async fn extract_search_result_links(
        &self,
        session_id: Option<&str>,
        target: &BrowserTargetIdentity,
        token: Option<&TaskToken>,
        timeout: Duration,
    ) -> Result<Vec<BrowserElement>, BrowserError> {
        extract_search_result_links_with_transport(
            self.transport.as_ref(),
            session_id,
            target,
            token,
            timeout,
        )
        .await
    }
}

#[derive(Debug, Clone, Default)]
struct DomNodeMeta {
    tag: String,
    attributes: HashMap<String, String>,
    text: String,
    frame_id: String,
    origin: String,
}

#[derive(Debug, Clone)]
struct AxNodeInfo {
    node_id: String,
    parent_id: Option<String>,
    child_ids: Vec<String>,
    backend_node_id: Option<i64>,
    frame_id: Option<String>,
    explicit_origin: Option<String>,
    raw_role: String,
    name: String,
    value: String,
    placeholder: String,
    ignored: bool,
    hidden: bool,
    disabled: bool,
    editable: bool,
    readonly: bool,
    focusable: bool,
    focused: bool,
    multiline: bool,
    protected: bool,
}

pub(crate) async fn discover_elements_with_transport(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    target: &BrowserTargetIdentity,
    token: Option<&TaskToken>,
    timeout: Duration,
) -> Result<Vec<BrowserElement>, BrowserError> {
    discover_elements_for_hint_with_transport(transport, session_id, target, None, token, timeout)
        .await
}

pub(crate) async fn discover_elements_for_hint_with_transport(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    target: &BrowserTargetIdentity,
    hint: Option<&BrowserElementHint>,
    token: Option<&TaskToken>,
    timeout: Duration,
) -> Result<Vec<BrowserElement>, BrowserError> {
    check_token(token, "before Accessibility.getFullAXTree")?;
    let ax_resp = transport
        .send_command(
            session_id,
            "Accessibility.getFullAXTree",
            json!({}),
            token,
            timeout,
        )
        .await?;

    check_token(token, "before DOM.getDocument")?;
    // Request a shallow root document (depth 2) rather than full-subtree `depth: -1`,
    // which can exceed Chrome Native Messaging frame budgets or time out on massive SPAs
    // like ChatGPT/Gemini. Per-candidate DOM attributes are fetched cleanly via
    // targeted `DOM.describeNode` calls below for matching AX candidates only.
    let dom_resp = transport
        .send_command(
            session_id,
            "DOM.getDocument",
            json!({ "depth": 2, "pierce": true }),
            token,
            timeout,
        )
        .await?;

    let mut dom_by_backend = HashMap::new();
    let mut frame_origins = HashMap::new();
    if let Some(root) = dom_resp.get("root").filter(|v| v.is_object()) {
        let default_origin = if target.origin.is_empty() {
            root.get("documentURL")
                .and_then(Value::as_str)
                .map(extract_origin)
                .unwrap_or_default()
        } else {
            target.origin.clone()
        };
        let default_frame = root
            .get("frameId")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string();
        collect_dom_metadata(
            root,
            &default_frame,
            &default_origin,
            &mut dom_by_backend,
            &mut frame_origins,
        );
    }

    let ax_nodes = parse_ax_nodes(&ax_resp);
    let ax_by_id: HashMap<&str, &AxNodeInfo> =
        ax_nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();

    let hint_query_spec = hint.map(|h| parse_query_spec(&h.query, h.role.as_ref()));

    let mut elements = Vec::new();
    let mut seen_backend_ids = HashSet::new();

    for ax in &ax_nodes {
        let mut dom_meta = ax
            .backend_node_id
            .filter(|id| *id > 0)
            .and_then(|id| dom_by_backend.get(&id).cloned());

        let tentative_interactive = is_candidate_ax_node(ax, dom_meta.as_ref());
        if !tentative_interactive {
            continue;
        }
        if is_nested_contenteditable_text_child(ax, dom_meta.as_ref(), &ax_by_id) {
            continue;
        }

        // Fast pre-filter when resolving/waiting for a specific hint (e.g. empty hint looking
        // exclusively for an editable prompt input on large SPAs like Gemini/ChatGPT) so we avoid
        // issuing ~150+ serial DOM.getBoxModel IPC calls on unrelated buttons and links.
        if let (Some(h), Some(spec)) = (hint, hint_query_spec.as_ref()) {
            if !h.include_links
                && matches!(
                    ax.raw_role.trim().to_ascii_lowercase().as_str(),
                    "link" | "anchor"
                )
            {
                continue;
            }
            if spec.raw_normalized.is_empty() && spec.effective_role.is_none() {
                let maybe_editable = ax.editable
                    || is_likely_editable_role(&ax.raw_role)
                    || dom_meta.as_ref().is_some_and(|d| {
                        matches!(d.tag.as_str(), "input" | "textarea")
                            || d.attributes.contains_key("contenteditable")
                    });
                if !maybe_editable {
                    continue;
                }
            } else if let Some(ref req_role) = spec.effective_role {
                let pre = build_browser_element(
                    ax,
                    dom_meta.as_ref(),
                    &ax_by_id,
                    &frame_origins,
                    target,
                    None,
                    !ax.ignored && !ax.hidden,
                );
                if !role_compatible(&pre, Some(req_role)) {
                    continue;
                }
            }
        }

        if let Some(backend_id) = ax.backend_node_id.filter(|id| *id > 0) {
            if !seen_backend_ids.insert(backend_id) {
                continue;
            }

            if dom_meta.is_none() && !ax.ignored && !ax.hidden {
                check_token(token, "before DOM.describeNode during discovery")?;
                let desc = transport
                    .send_command(
                        session_id,
                        "DOM.describeNode",
                        json!({ "backendNodeId": backend_id, "depth": 1 }),
                        token,
                        timeout,
                    )
                    .await?;
                if let Some(node) = desc.get("node").filter(|v| v.is_object()) {
                    let meta = parse_single_dom_node(
                        node,
                        ax.frame_id.as_deref().unwrap_or("main"),
                        &target.origin,
                    );
                    if !meta.frame_id.is_empty() && !meta.origin.is_empty() {
                        frame_origins
                            .entry(meta.frame_id.clone())
                            .or_insert_with(|| meta.origin.clone());
                    }
                    dom_meta = Some(meta);
                }
            }
        }

        if is_nested_contenteditable_text_child(ax, dom_meta.as_ref(), &ax_by_id) {
            continue;
        }

        let mut box_rect: Option<(f64, f64, f64, f64)> = None;
        let mut box_visible = !ax.ignored && !ax.hidden;
        if box_visible && let Some(backend_id) = ax.backend_node_id.filter(|id| *id > 0) {
            check_token(token, "before DOM.getBoxModel during discovery")?;
            match transport
                .send_command(
                    session_id,
                    "DOM.getBoxModel",
                    json!({ "backendNodeId": backend_id }),
                    token,
                    timeout,
                )
                .await
            {
                Ok(val) => {
                    if let Some(model) = val.get("model").filter(|v| v.is_object()) {
                        if let Some(rect) = parse_box_model_rect(model) {
                            if rect.2 <= 0.0 || rect.3 <= 0.0 {
                                box_visible = false;
                            } else {
                                box_rect = Some(rect);
                            }
                        } else {
                            box_visible = false;
                        }
                    }
                }
                Err(BrowserError::ProtocolError { message, .. }) => {
                    debug!(
                        backend_id,
                        %message,
                        "DOM.getBoxModel reported unavailable layout box; marking hidden"
                    );
                    box_visible = false;
                }
                Err(err) => return Err(err),
            }
        }

        let elem = build_browser_element(
            ax,
            dom_meta.as_ref(),
            &ax_by_id,
            &frame_origins,
            target,
            box_rect,
            box_visible,
        );
        elements.push(elem);
    }

    Ok(elements)
}

/// Deterministically resolves a single safe, same-origin, visible, enabled element matching `hint`.
///
/// Never guesses `[0]` when multiple plausible candidates match (`BrowserError::AmbiguousElement`),
/// rejects cross-origin controls (`BrowserError::CrossOriginBlocked`), and refuses disabled,
/// hidden, or policy-blocked password fields (`BrowserError::ElementNotInteractable`).
pub fn resolve_elements(
    elements: &[BrowserElement],
    hint: &BrowserElementHint,
    expected_target: &BrowserTargetIdentity,
) -> Result<BrowserElement, BrowserError> {
    let parsed_ordinal = hint
        .result_index
        .or_else(|| parse_ordinal_result_index(&hint.query));

    if let Some(result_idx) = parsed_ordinal {
        return resolve_by_result_index(elements, hint, expected_target, result_idx);
    }

    let query_spec = parse_query_spec(&hint.query, hint.role.as_ref());

    // Partition candidates by policy/frame/origin/interactability so we can give precise errors
    // when all matching candidates are blocked or unavailable, while excluding non-interactable
    // noise when a genuinely interactable control matches.
    let mut interactable_pool = Vec::new();
    let mut cross_origin_matches = Vec::new();
    let mut frame_mismatch_matches = Vec::new();
    let mut password_blocked_matches = Vec::new();
    let mut non_interactable_matches = Vec::new();

    for elem in elements {
        if !hint.include_links && elem.role == BrowserElementRole::Link {
            continue;
        }
        if !role_compatible(elem, query_spec.effective_role.as_ref()) {
            continue;
        }

        let is_cross_origin = is_cross_origin_element(elem, expected_target);
        let frame_ok = hint
            .frame_id
            .as_deref()
            .is_none_or(|expected| elem.frame_id == expected);

        if is_cross_origin {
            if element_matches_any_tier(elem, &query_spec) {
                cross_origin_matches.push(elem.clone());
            }
            continue;
        }

        if !frame_ok {
            if element_matches_any_tier(elem, &query_spec) {
                frame_mismatch_matches.push(elem.clone());
            }
            continue;
        }

        if elem.is_password && !hint.allow_password_fields {
            if element_matches_any_tier(elem, &query_spec) {
                password_blocked_matches.push(elem.clone());
            }
            continue;
        }

        if !elem.visible || !elem.enabled {
            if element_matches_any_tier(elem, &query_spec) {
                non_interactable_matches.push(elem.clone());
            }
            continue;
        }

        interactable_pool.push(elem.clone());
    }

    if let Some(resolved) = match_tiered(&interactable_pool, &query_spec, &hint.query)? {
        return Ok(resolved);
    }

    if query_spec.raw_normalized.is_empty() && hint.role.is_none() {
        let editable_pool: Vec<BrowserElement> = interactable_pool
            .iter()
            .filter(|e| e.editable && e.enabled && e.visible)
            .cloned()
            .collect();
        let focused_editable: Vec<BrowserElement> = editable_pool
            .iter()
            .filter(|e| e.focused)
            .cloned()
            .collect();
        if focused_editable.len() == 1 {
            return Ok(focused_editable.into_iter().next().unwrap());
        }
        if editable_pool.len() == 1 {
            return Ok(editable_pool.into_iter().next().unwrap());
        }
        if editable_pool.len() > 1 {
            if expected_target.url.contains("chatgpt.com")
                || expected_target.url.contains("gemini.google.com")
            {
                let message_fields: Vec<BrowserElement> = editable_pool
                    .iter()
                    .filter(|e| e.role == BrowserElementRole::MessageField)
                    .cloned()
                    .collect();
                if message_fields.len() == 1 {
                    return Ok(message_fields.into_iter().next().unwrap());
                }
            }
            return evaluate_tier(editable_pool, &hint.query)
                .map(|opt| opt.expect("editable_pool len > 1 returns AmbiguousElement"));
        }
    }

    if let Some(cross) = cross_origin_matches.first() {
        return Err(BrowserError::CrossOriginBlocked {
            expected_origin: expected_target.origin.clone(),
            actual_origin: cross.origin.clone(),
        });
    }

    if let Some(mismatch) = frame_mismatch_matches.first() {
        let expected_frame = hint.frame_id.as_deref().unwrap_or("main");
        return Err(BrowserError::ElementNotInteractable {
            element: mismatch.redacted_label(),
            reason: format!(
                "element belongs to frame '{}' instead of requested '{}'",
                mismatch.frame_id, expected_frame
            ),
        });
    }

    if let Some(pw) = password_blocked_matches.first() {
        return Err(BrowserError::ElementNotInteractable {
            element: pw.redacted_label(),
            reason: "password field interaction is blocked unless allow_password_fields is enabled"
                .to_string(),
        });
    }

    if let Some(blocked) = non_interactable_matches.first() {
        let reason = if !blocked.visible && !blocked.enabled {
            "element is hidden and disabled"
        } else if !blocked.visible {
            "element is hidden"
        } else {
            "element is disabled"
        };
        return Err(BrowserError::ElementNotInteractable {
            element: blocked.redacted_label(),
            reason: reason.to_string(),
        });
    }

    Err(BrowserError::ElementNotInteractable {
        element: hint.query.clone(),
        reason: format!(
            "no matching interactable element found for '{}'",
            hint.query
        ),
    })
}

/// Revalidates a target element immediately prior to interaction via CDP `DOM.describeNode`
/// and `DOM.getBoxModel` (with `Accessibility.getFullAXTree` fallback for minimal AX-only mocks).
pub async fn revalidate_element(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    element: &BrowserElement,
    expected_target: &BrowserTargetIdentity,
    token: Option<&TaskToken>,
    timeout: Duration,
) -> Result<BrowserElement, BrowserError> {
    check_token(token, "before revalidate_element")?;

    if !element.target_id.is_empty()
        && !expected_target.target_id.is_empty()
        && element.target_id != expected_target.target_id
    {
        return Err(BrowserError::StaleElement {
            element_id: element.element_id.clone(),
            reason: format!(
                "element belongs to target '{}' rather than '{}'",
                element.target_id, expected_target.target_id
            ),
        });
    }

    if is_cross_origin_element(element, expected_target) {
        return Err(BrowserError::CrossOriginBlocked {
            expected_origin: expected_target.origin.clone(),
            actual_origin: element.origin.clone(),
        });
    }

    if element.backend_node_id <= 0 {
        return Err(BrowserError::StaleElement {
            element_id: element.element_id.clone(),
            reason: "element has invalid backend_node_id".to_string(),
        });
    }

    let mut updated = element.clone();

    check_token(token, "before DOM.describeNode in revalidate_element")?;
    let describe_res = transport
        .send_command(
            session_id,
            "DOM.describeNode",
            json!({ "backendNodeId": element.backend_node_id, "depth": 0 }),
            token,
            timeout,
        )
        .await;

    let mut describe_had_node = false;
    match describe_res {
        Ok(val) => {
            if let Some(node) = val.get("node").filter(|v| v.is_object()) {
                describe_had_node = true;
                if let Some(returned_id) = node.get("backendNodeId").and_then(Value::as_i64)
                    && returned_id != element.backend_node_id
                {
                    return Err(BrowserError::StaleElement {
                        element_id: element.element_id.clone(),
                        reason: format!(
                            "DOM node identity changed (expected {}, got {returned_id})",
                            element.backend_node_id
                        ),
                    });
                }

                let meta = parse_single_dom_node(node, &element.frame_id, &expected_target.origin);
                if !meta.origin.is_empty()
                    && !expected_target.origin.is_empty()
                    && meta.origin != expected_target.origin
                {
                    return Err(BrowserError::CrossOriginBlocked {
                        expected_origin: expected_target.origin.clone(),
                        actual_origin: meta.origin,
                    });
                }
                if !meta.frame_id.is_empty() {
                    updated.frame_id = meta.frame_id;
                }
                if !meta.origin.is_empty() {
                    updated.origin = meta.origin;
                }
                if !meta.tag.is_empty() {
                    updated.tag = meta.tag;
                }
                if let Some(input_type) = meta.attributes.get("type") {
                    let lower = input_type.to_ascii_lowercase();
                    if lower == "password" {
                        updated.is_password = true;
                        updated.role = BrowserElementRole::PasswordField;
                        updated.text.clear();
                    }
                    updated.input_type = Some(lower);
                }
                if is_dom_disabled(&meta.attributes) {
                    return Err(BrowserError::ElementNotInteractable {
                        element: updated.redacted_label(),
                        reason: "element is disabled in DOM".to_string(),
                    });
                }
                if is_dom_hidden(&meta.attributes) {
                    return Err(BrowserError::ElementNotInteractable {
                        element: updated.redacted_label(),
                        reason: "element is hidden in DOM".to_string(),
                    });
                }
            }
        }
        Err(BrowserError::ProtocolError { message, .. }) => {
            return Err(BrowserError::StaleElement {
                element_id: element.element_id.clone(),
                reason: format!("DOM.describeNode rejected node: {message}"),
            });
        }
        Err(err) => return Err(err),
    }

    check_token(token, "before DOM.getBoxModel in revalidate_element")?;
    let mut box_had_model = false;
    match transport
        .send_command(
            session_id,
            "DOM.getBoxModel",
            json!({ "backendNodeId": element.backend_node_id }),
            token,
            timeout,
        )
        .await
    {
        Ok(val) => {
            if let Some(model) = val.get("model").filter(|v| v.is_object()) {
                box_had_model = true;
                match parse_box_model_rect(model) {
                    Some(rect) if rect.2 > 0.0 && rect.3 > 0.0 => {
                        updated.rect = Some(rect);
                        updated.visible = true;
                    }
                    _ => {
                        return Err(BrowserError::ElementNotInteractable {
                            element: updated.redacted_label(),
                            reason: "element has zero-size or non-visible box model".to_string(),
                        });
                    }
                }
            }
        }
        Err(BrowserError::ProtocolError { message, .. }) => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("no node")
                || lower.contains("could not find node")
                || lower.contains("not found")
                || lower.contains("detached")
            {
                return Err(BrowserError::StaleElement {
                    element_id: element.element_id.clone(),
                    reason: format!("DOM.getBoxModel reported detached node: {message}"),
                });
            }
            return Err(BrowserError::ElementNotInteractable {
                element: updated.redacted_label(),
                reason: format!("element is not visible ({message})"),
            });
        }
        Err(err) => return Err(err),
    }

    // When neither DOM.describeNode nor DOM.getBoxModel returned structured data (minimal AX-only mock),
    // verify freshness and state directly against Accessibility.getFullAXTree.
    if !describe_had_node && !box_had_model {
        check_token(
            token,
            "before Accessibility.getFullAXTree in revalidate_element",
        )?;
        let ax_resp = transport
            .send_command(
                session_id,
                "Accessibility.getFullAXTree",
                json!({}),
                token,
                timeout,
            )
            .await?;
        let ax_nodes = parse_ax_nodes(&ax_resp);
        if !ax_nodes.is_empty() {
            let Some(found) = ax_nodes
                .iter()
                .find(|n| n.backend_node_id == Some(element.backend_node_id))
            else {
                return Err(BrowserError::StaleElement {
                    element_id: element.element_id.clone(),
                    reason: "element is no longer present in Accessibility tree".to_string(),
                });
            };
            if let Some(origin) = found.explicit_origin.as_deref()
                && !origin.is_empty()
                && !expected_target.origin.is_empty()
                && origin != expected_target.origin
            {
                return Err(BrowserError::CrossOriginBlocked {
                    expected_origin: expected_target.origin.clone(),
                    actual_origin: origin.to_string(),
                });
            }
            if found.ignored || found.hidden {
                return Err(BrowserError::ElementNotInteractable {
                    element: updated.redacted_label(),
                    reason: "element is hidden or ignored in Accessibility tree".to_string(),
                });
            }
            if found.disabled {
                return Err(BrowserError::ElementNotInteractable {
                    element: updated.redacted_label(),
                    reason: "element is disabled in Accessibility tree".to_string(),
                });
            }
            updated.enabled = true;
            updated.visible = true;
            updated.focused = found.focused;
        }
    }

    if !updated.visible {
        return Err(BrowserError::ElementNotInteractable {
            element: updated.redacted_label(),
            reason: "element is hidden".to_string(),
        });
    }
    if !updated.enabled {
        return Err(BrowserError::ElementNotInteractable {
            element: updated.redacted_label(),
            reason: "element is disabled".to_string(),
        });
    }

    Ok(updated)
}

/// Extracts visible text strictly from CDP `Accessibility.getFullAXTree` (no JS evaluation),
/// omitting hidden/ignored subtrees and redacting/omitting password field values, bounded to `max_chars`.
pub async fn read_page_text(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    max_chars: usize,
    token: Option<&TaskToken>,
    timeout: Duration,
) -> Result<String, BrowserError> {
    check_token(token, "before read_page_text")?;
    if max_chars == 0 {
        return Ok(String::new());
    }

    let ax_resp = transport
        .send_command(
            session_id,
            "Accessibility.getFullAXTree",
            json!({}),
            token,
            timeout,
        )
        .await?;

    check_token(token, "after Accessibility.getFullAXTree in read_page_text")?;

    let nodes = parse_ax_nodes(&ax_resp);
    if nodes.is_empty() {
        return Ok(String::new());
    }

    let mut chunks = Vec::new();
    let has_hierarchy = nodes
        .iter()
        .any(|n| !n.child_ids.is_empty() || n.parent_id.is_some());

    if has_hierarchy {
        let by_id: HashMap<&str, &AxNodeInfo> =
            nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let mut child_set = HashSet::new();
        for node in &nodes {
            for cid in &node.child_ids {
                child_set.insert(cid.as_str());
            }
        }
        let mut visited = HashSet::new();
        for node in &nodes {
            let is_root = node
                .parent_id
                .as_deref()
                .is_none_or(|pid| !by_id.contains_key(pid))
                && !child_set.contains(node.node_id.as_str());
            if is_root {
                collect_visible_ax_text(node, &by_id, &mut visited, &mut chunks);
            }
        }
        // Fallback for disconnected fragments.
        for node in &nodes {
            if !visited.contains(node.node_id.as_str()) {
                collect_visible_ax_text(node, &by_id, &mut visited, &mut chunks);
            }
        }
    } else {
        for node in &nodes {
            if node.ignored || node.hidden || is_password_ax_node(node, None) {
                continue;
            }
            let role_lower = node.raw_role.to_ascii_lowercase();
            if role_lower == "inlinetextbox" {
                continue;
            }
            push_node_text_chunks(node, &mut chunks);
        }
    }

    let joined = normalize_joined_text(&chunks);
    Ok(truncate_chars(&joined, max_chars))
}

fn check_token(token: Option<&TaskToken>, context: &str) -> Result<(), BrowserError> {
    if token.is_some_and(TaskToken::is_stale) {
        return Err(BrowserError::Cancelled(format!(
            "stale task token {context}"
        )));
    }
    Ok(())
}

fn collect_dom_metadata(
    node: &Value,
    inherited_frame: &str,
    inherited_origin: &str,
    out: &mut HashMap<i64, DomNodeMeta>,
    frame_origins: &mut HashMap<String, String>,
) {
    let frame_id = node
        .get("frameId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(inherited_frame)
        .to_string();

    let origin = node
        .get("documentURL")
        .and_then(Value::as_str)
        .map(extract_origin)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| inherited_origin.to_string());

    if !frame_id.is_empty() && !origin.is_empty() {
        frame_origins
            .entry(frame_id.clone())
            .or_insert_with(|| origin.clone());
    }

    if let Some(backend_id) = node.get("backendNodeId").and_then(Value::as_i64)
        && backend_id > 0
    {
        let meta = parse_single_dom_node(node, &frame_id, &origin);
        out.insert(backend_id, meta);
    }

    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            collect_dom_metadata(child, &frame_id, &origin, out, frame_origins);
        }
    }
    if let Some(shadows) = node.get("shadowRoots").and_then(Value::as_array) {
        for shadow in shadows {
            collect_dom_metadata(shadow, &frame_id, &origin, out, frame_origins);
        }
    }
    if let Some(content_doc) = node.get("contentDocument").filter(|v| v.is_object()) {
        collect_dom_metadata(content_doc, &frame_id, &origin, out, frame_origins);
    }
}

fn parse_single_dom_node(
    node: &Value,
    inherited_frame: &str,
    inherited_origin: &str,
) -> DomNodeMeta {
    let tag = node
        .get("localName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| node.get("nodeName").and_then(Value::as_str))
        .unwrap_or("")
        .to_ascii_lowercase();

    let frame_id = node
        .get("frameId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(inherited_frame)
        .to_string();

    let origin = node
        .get("documentURL")
        .and_then(Value::as_str)
        .map(extract_origin)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| inherited_origin.to_string());

    let attributes = parse_dom_attributes(node.get("attributes"));
    let text = collect_direct_dom_text(node);

    DomNodeMeta {
        tag,
        attributes,
        text,
        frame_id,
        origin,
    }
}

fn parse_dom_attributes(raw: Option<&Value>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    match raw {
        Some(Value::Array(items)) => {
            let mut idx = 0;
            while idx + 1 < items.len() {
                if let Some(key) = items[idx].as_str() {
                    let val = value_as_string(&items[idx + 1]).unwrap_or_default();
                    map.insert(key.to_ascii_lowercase(), val);
                }
                idx += 2;
            }
        }
        Some(Value::Object(obj)) => {
            for (k, v) in obj {
                let val = value_as_string(v).unwrap_or_default();
                map.insert(k.to_ascii_lowercase(), val);
            }
        }
        _ => {}
    }
    map
}

fn collect_direct_dom_text(node: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            let node_type = child.get("nodeType").and_then(Value::as_i64);
            let node_name = child.get("nodeName").and_then(Value::as_str).unwrap_or("");
            if node_type == Some(3) || node_name == "#text" {
                if let Some(val) = child.get("nodeValue").and_then(Value::as_str) {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_string());
                    }
                }
            } else {
                let nested = collect_direct_dom_text(child);
                if !nested.is_empty() {
                    parts.push(nested);
                }
            }
        }
    }
    parts.join(" ")
}

fn parse_ax_nodes(resp: &Value) -> Vec<AxNodeInfo> {
    let Some(nodes) = resp.get("nodes").and_then(Value::as_array) else {
        return Vec::new();
    };

    nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| {
            let node_id = node
                .get("nodeId")
                .and_then(value_as_string)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("ax-{idx}"));
            let parent_id = node
                .get("parentId")
                .and_then(value_as_string)
                .filter(|s| !s.is_empty());
            let child_ids = node
                .get("childIds")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(value_as_string).collect())
                .unwrap_or_default();
            let backend_node_id = node.get("backendDOMNodeId").and_then(Value::as_i64);
            let frame_id = node
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty());
            let explicit_origin = node
                .get("origin")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty());

            let raw_role = extract_ax_string(node.get("role")).unwrap_or_default();
            let name = extract_ax_string(node.get("name")).unwrap_or_default();
            let value = extract_ax_string(node.get("value")).unwrap_or_default();
            let ignored = node
                .get("ignored")
                .and_then(extract_ax_bool_from_val)
                .unwrap_or(false);

            let mut props = HashMap::new();
            if let Some(arr) = node.get("properties").and_then(Value::as_array) {
                for prop in arr {
                    if let Some(pname) = prop.get("name").and_then(Value::as_str)
                        && let Some(pval) = prop.get("value")
                    {
                        props.insert(pname.to_ascii_lowercase(), pval.clone());
                    }
                }
            }

            let disabled = prop_bool(&props, node, "disabled");
            let readonly = prop_bool(&props, node, "readonly");
            let focusable = prop_bool(&props, node, "focusable");
            let focused = prop_bool(&props, node, "focused");
            let multiline = prop_bool(&props, node, "multiline");
            let protected = prop_bool(&props, node, "protected")
                || prop_bool(&props, node, "is_password")
                || prop_bool(&props, node, "password");
            let hidden = prop_bool(&props, node, "hidden") || prop_bool(&props, node, "hiddenroot");
            let editable = prop_editable(&props, node);
            let placeholder = props
                .get("placeholder")
                .or_else(|| node.get("placeholder"))
                .and_then(|v| extract_ax_string(Some(v)))
                .unwrap_or_default();

            AxNodeInfo {
                node_id,
                parent_id,
                child_ids,
                backend_node_id,
                frame_id,
                explicit_origin,
                raw_role,
                name,
                value,
                placeholder,
                ignored,
                hidden,
                disabled,
                editable,
                readonly,
                focusable,
                focused,
                multiline,
                protected,
            }
        })
        .collect()
}

fn value_as_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn extract_ax_string(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(inner) = val.get("value") {
        return value_as_string(inner);
    }
    value_as_string(val)
}

fn extract_ax_bool_from_val(val: &Value) -> Option<bool> {
    if let Some(inner) = val.get("value") {
        return extract_ax_bool_from_val(inner);
    }
    match val {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" | "none" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn prop_bool(props: &HashMap<String, Value>, node: &Value, key: &str) -> bool {
    props
        .get(key)
        .or_else(|| node.get(key))
        .and_then(extract_ax_bool_from_val)
        .unwrap_or(false)
}

fn prop_editable(props: &HashMap<String, Value>, node: &Value) -> bool {
    let Some(val) = props.get("editable").or_else(|| node.get("editable")) else {
        return false;
    };
    let inner = val.get("value").unwrap_or(val);
    match inner {
        Value::Bool(b) => *b,
        Value::String(s) => {
            let lower = s.trim().to_ascii_lowercase();
            !lower.is_empty() && lower != "false" && lower != "none"
        }
        _ => false,
    }
}

fn is_candidate_ax_node(ax: &AxNodeInfo, dom: Option<&DomNodeMeta>) -> bool {
    let role_lower = ax.raw_role.trim().to_ascii_lowercase();
    if matches!(
        role_lower.as_str(),
        "statictext" | "inlinetextbox" | "linebreak"
    ) {
        return false;
    }
    if matches!(
        role_lower.as_str(),
        "" | "none"
            | "rootwebarea"
            | "webarea"
            | "document"
            | "generic"
            | "genericcontainer"
            | "paragraph"
            | "heading"
            | "list"
            | "listitem"
            | "group"
            | "region"
            | "main"
            | "banner"
            | "navigation"
            | "contentinfo"
            | "image"
            | "img"
    ) && !ax.editable
        && dom.is_none_or(|d| !matches!(d.tag.as_str(), "input" | "textarea" | "button" | "select"))
    {
        return false;
    }

    if is_interactive_role_name(&role_lower) || ax.editable {
        return true;
    }

    if let Some(d) = dom {
        if matches!(d.tag.as_str(), "input" | "textarea" | "button" | "select") {
            return true;
        }
        if d.tag == "a" && d.attributes.contains_key("href") {
            return true;
        }
    }

    ax.focusable && (!ax.name.trim().is_empty() || dom.is_some_and(|d| !d.tag.is_empty()))
}

fn is_nested_contenteditable_text_child(
    ax: &AxNodeInfo,
    dom: Option<&DomNodeMeta>,
    ax_by_id: &HashMap<&str, &AxNodeInfo>,
) -> bool {
    if let Some(d) = dom {
        if matches!(
            d.tag.as_str(),
            "input" | "textarea" | "select" | "button" | "a"
        ) || d.attributes.contains_key("contenteditable")
        {
            return false;
        }
        if !matches!(d.tag.as_str(), "#text" | "p" | "span" | "br" | "div") {
            return false;
        }
    } else {
        let role_lower = ax.raw_role.trim().to_ascii_lowercase();
        if !matches!(
            role_lower.as_str(),
            "statictext" | "inlinetextbox" | "paragraph" | "generic" | "genericcontainer"
        ) {
            return false;
        }
    }

    let mut cur_parent = ax.parent_id.as_deref();
    for _ in 0..8 {
        let Some(pid) = cur_parent else {
            break;
        };
        let Some(parent) = ax_by_id.get(pid) else {
            break;
        };
        let parent_role = parent.raw_role.trim().to_ascii_lowercase();
        if matches!(parent_role.as_str(), "rootwebarea" | "webarea" | "document") {
            break;
        }
        if parent.editable {
            return true;
        }
        cur_parent = parent.parent_id.as_deref();
    }
    false
}

fn is_likely_editable_role(raw_role: &str) -> bool {
    matches!(
        raw_role.trim().to_ascii_lowercase().as_str(),
        "searchbox"
            | "textbox"
            | "textfield"
            | "text"
            | "textarea"
            | "password"
            | "passwordfield"
            | "email"
            | "emailfield"
            | "messagefield"
            | "combobox"
    )
}

fn is_interactive_role_name(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "searchbox"
            | "textbox"
            | "textfield"
            | "text"
            | "textarea"
            | "password"
            | "passwordfield"
            | "email"
            | "emailfield"
            | "messagefield"
            | "button"
            | "submit"
            | "togglebutton"
            | "switch"
            | "link"
            | "anchor"
            | "combobox"
            | "listbox"
            | "select"
            | "popupbutton"
            | "menubutton"
            | "checkbox"
            | "radio"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "option"
            | "tab"
    )
}

fn parse_box_model_rect(model: &Value) -> Option<(f64, f64, f64, f64)> {
    let quad = model
        .get("content")
        .or_else(|| model.get("border"))
        .or_else(|| model.get("padding"))
        .and_then(Value::as_array);

    if let Some(q) = quad
        && q.len() >= 8
    {
        let xs = [
            q[0].as_f64()?,
            q[2].as_f64()?,
            q[4].as_f64()?,
            q[6].as_f64()?,
        ];
        let ys = [
            q[1].as_f64()?,
            q[3].as_f64()?,
            q[5].as_f64()?,
            q[7].as_f64()?,
        ];
        let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
        let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
        let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
        let width = model
            .get("width")
            .and_then(Value::as_f64)
            .unwrap_or(max_x - min_x);
        let height = model
            .get("height")
            .and_then(Value::as_f64)
            .unwrap_or(max_y - min_y);
        return Some((min_x, min_y, width.max(0.0), height.max(0.0)));
    }

    let width = model.get("width").and_then(Value::as_f64)?;
    let height = model.get("height").and_then(Value::as_f64)?;
    Some((0.0, 0.0, width.max(0.0), height.max(0.0)))
}

fn is_dom_disabled(attrs: &HashMap<String, String>) -> bool {
    attrs.contains_key("disabled")
        || attrs
            .get("aria-disabled")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

fn is_dom_hidden(attrs: &HashMap<String, String>) -> bool {
    attrs.contains_key("hidden")
        || attrs
            .get("aria-hidden")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        || attrs
            .get("type")
            .is_some_and(|v| v.eq_ignore_ascii_case("hidden"))
}

fn is_password_ax_node(ax: &AxNodeInfo, dom: Option<&DomNodeMeta>) -> bool {
    if ax.protected {
        return true;
    }
    let role_lower = ax.raw_role.trim().to_ascii_lowercase();
    if matches!(role_lower.as_str(), "password" | "passwordfield") {
        return true;
    }
    if let Some(input_type) = dom.and_then(|d| d.attributes.get("type")) {
        return input_type.eq_ignore_ascii_case("password");
    }
    // Minimal AX-only mock fallback: editable textbox whose label explicitly identifies password.
    let is_textbox = matches!(role_lower.as_str(), "textbox" | "textfield" | "text") || ax.editable;
    if is_textbox {
        let name_lower = ax.name.to_ascii_lowercase();
        let placeholder_lower = ax.placeholder.to_ascii_lowercase();
        return (name_lower.contains("password") || placeholder_lower.contains("password"))
            && !name_lower.contains("show password");
    }
    false
}

fn build_browser_element(
    ax: &AxNodeInfo,
    dom: Option<&DomNodeMeta>,
    ax_by_id: &HashMap<&str, &AxNodeInfo>,
    frame_origins: &HashMap<String, String>,
    target: &BrowserTargetIdentity,
    rect: Option<(f64, f64, f64, f64)>,
    box_visible: bool,
) -> BrowserElement {
    let backend_node_id = ax.backend_node_id.unwrap_or(0);
    let element_id = if backend_node_id > 0 {
        format!("be-{backend_node_id}")
    } else {
        format!("ax-{}", ax.node_id)
    };

    let tag = dom
        .map(|d| d.tag.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| infer_tag_from_ax_role(&ax.raw_role).to_string());

    let input_type = dom
        .and_then(|d| d.attributes.get("type"))
        .map(|s| s.to_ascii_lowercase());

    let placeholder = dom
        .and_then(|d| d.attributes.get("placeholder"))
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ax.placeholder.clone());

    let name = if !ax.name.trim().is_empty() {
        ax.name.trim().to_string()
    } else if let Some(aria) = dom.and_then(|d| d.attributes.get("aria-label")) {
        aria.trim().to_string()
    } else if let Some(dom_name) = dom.and_then(|d| d.attributes.get("name")) {
        dom_name.trim().to_string()
    } else {
        String::new()
    };

    let is_password = is_password_ax_node(ax, dom);
    let role = classify_role(
        ax,
        dom,
        &tag,
        input_type.as_deref(),
        &name,
        &placeholder,
        is_password,
    );

    let dom_disabled = dom.is_some_and(|d| is_dom_disabled(&d.attributes));
    let dom_hidden = dom.is_some_and(|d| is_dom_hidden(&d.attributes));
    let dom_readonly = dom.is_some_and(|d| {
        d.attributes.contains_key("readonly")
            || d.attributes
                .get("aria-readonly")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    });
    let contenteditable = dom.is_some_and(|d| {
        d.attributes.get("contenteditable").is_some_and(|v| {
            v.is_empty()
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("plaintext-only")
        })
    });

    let enabled = !ax.disabled && !dom_disabled;
    let visible = !ax.hidden && !ax.ignored && !dom_hidden && box_visible;
    let editable = !ax.readonly
        && !dom_readonly
        && (ax.editable
            || contenteditable
            || (role == BrowserElementRole::Combobox
                && matches!(tag.to_ascii_lowercase().as_str(), "input" | "textarea"))
            || matches!(
                role,
                BrowserElementRole::SearchBox
                    | BrowserElementRole::TextInput
                    | BrowserElementRole::EmailField
                    | BrowserElementRole::PasswordField
                    | BrowserElementRole::MessageField
            ));

    let text = if is_password {
        String::new()
    } else if !ax.value.trim().is_empty() {
        ax.value.trim().to_string()
    } else if let Some(dom_text) = dom.map(|d| d.text.trim()).filter(|s| !s.is_empty()) {
        dom_text.to_string()
    } else {
        collect_child_ax_label(ax, ax_by_id)
    };

    let frame_id = ax
        .frame_id
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| dom.map(|d| d.frame_id.clone()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "main".to_string());

    let origin = ax
        .explicit_origin
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| dom.map(|d| d.origin.clone()).filter(|s| !s.is_empty()))
        .or_else(|| frame_origins.get(&frame_id).cloned())
        .unwrap_or_else(|| target.origin.clone());

    BrowserElement {
        element_id,
        backend_node_id,
        ax_node_id: Some(ax.node_id.clone()),
        frame_id,
        origin,
        target_id: target.target_id.clone(),
        role,
        tag,
        name,
        text,
        placeholder,
        input_type,
        enabled,
        editable,
        visible,
        is_password,
        focused: ax.focused,
        rect,
    }
}

fn collect_child_ax_label(ax: &AxNodeInfo, ax_by_id: &HashMap<&str, &AxNodeInfo>) -> String {
    let mut parts = Vec::new();
    for cid in &ax.child_ids {
        if let Some(child) = ax_by_id.get(cid.as_str())
            && !child.ignored
            && !child.hidden
        {
            let text = if !child.name.trim().is_empty() {
                child.name.trim()
            } else {
                child.value.trim()
            };
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
    }
    parts.join(" ")
}

fn infer_tag_from_ax_role(raw_role: &str) -> &'static str {
    match raw_role.trim().to_ascii_lowercase().as_str() {
        "button" | "submit" | "togglebutton" | "switch" => "button",
        "link" | "anchor" => "a",
        "searchbox" | "textbox" | "textfield" | "text" | "password" | "passwordfield" | "email"
        | "emailfield" | "checkbox" | "radio" => "input",
        "textarea" | "messagefield" => "textarea",
        "combobox" | "listbox" | "select" => "select",
        _ => "div",
    }
}

fn classify_role(
    ax: &AxNodeInfo,
    dom: Option<&DomNodeMeta>,
    tag: &str,
    input_type: Option<&str>,
    name: &str,
    placeholder: &str,
    is_password: bool,
) -> BrowserElementRole {
    if is_password {
        return BrowserElementRole::PasswordField;
    }

    let role_lower = ax.raw_role.trim().to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();
    let placeholder_lower = placeholder.to_ascii_lowercase();
    let dom_name_lower = dom
        .and_then(|d| d.attributes.get("name"))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let dom_id_lower = dom
        .and_then(|d| d.attributes.get("id"))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    let is_text_like = matches!(
        role_lower.as_str(),
        "searchbox"
            | "textbox"
            | "textfield"
            | "text"
            | "textarea"
            | "email"
            | "emailfield"
            | "messagefield"
    ) || tag == "textarea"
        || (role_lower == "combobox" && (ax.editable || tag == "input"))
        || (tag == "input"
            && !matches!(
                input_type,
                Some("button" | "submit" | "reset" | "checkbox" | "radio" | "image" | "hidden")
            ));

    if role_lower == "searchbox" || input_type == Some("search") {
        return BrowserElementRole::SearchBox;
    }

    if role_lower == "email" || role_lower == "emailfield" || input_type == Some("email") {
        return BrowserElementRole::EmailField;
    }

    if role_lower == "messagefield" {
        return BrowserElementRole::MessageField;
    }

    if is_text_like
        && (name_lower.contains("search")
            || placeholder_lower.contains("search")
            || dom_name_lower == "q"
            || dom_name_lower.contains("search")
            || dom_id_lower.contains("search"))
    {
        return BrowserElementRole::SearchBox;
    }

    if is_text_like
        && (name_lower.contains("email")
            || placeholder_lower.contains("email")
            || dom_name_lower.contains("email"))
    {
        return BrowserElementRole::EmailField;
    }

    if (is_text_like || ax.editable)
        && (name_lower.contains("message")
            || placeholder_lower.contains("message")
            || name_lower.contains("compose")
            || placeholder_lower.contains("compose")
            || name_lower.contains("reply")
            || placeholder_lower.contains("reply")
            || name_lower.contains("comment")
            || placeholder_lower.contains("comment")
            || name_lower.contains("chat")
            || placeholder_lower.contains("chat")
            || dom_name_lower.contains("message")
            || (ax.editable && ax.multiline && dom_id_lower.contains("prompt"))
            || (ax.multiline
                && (name_lower.contains("body")
                    || placeholder_lower.contains("body")
                    || name_lower.contains("prompt")
                    || placeholder_lower.contains("prompt"))))
    {
        return BrowserElementRole::MessageField;
    }

    if is_text_like || ax.editable {
        return BrowserElementRole::TextInput;
    }

    if matches!(
        role_lower.as_str(),
        "button" | "submit" | "togglebutton" | "switch"
    ) || tag == "button"
        || (tag == "input" && matches!(input_type, Some("submit" | "button" | "reset" | "image")))
    {
        return BrowserElementRole::Button;
    }

    if matches!(role_lower.as_str(), "link" | "anchor")
        || (tag == "a" && dom.is_some_and(|d| d.attributes.contains_key("href")))
    {
        return BrowserElementRole::Link;
    }

    if matches!(
        role_lower.as_str(),
        "combobox" | "listbox" | "select" | "popupbutton" | "menubutton"
    ) || tag == "select"
    {
        if name_lower.contains("search") || placeholder_lower.contains("search") {
            return BrowserElementRole::SearchBox;
        }
        return BrowserElementRole::Combobox;
    }

    if matches!(role_lower.as_str(), "checkbox" | "radio")
        || (tag == "input" && matches!(input_type, Some("checkbox" | "radio")))
    {
        return BrowserElementRole::Checkbox;
    }

    if matches!(
        role_lower.as_str(),
        "menuitem" | "menuitemcheckbox" | "menuitemradio" | "option" | "tab"
    ) {
        return BrowserElementRole::MenuItem;
    }

    BrowserElementRole::Other(ax.raw_role.clone())
}

#[derive(Debug, Clone)]
struct QuerySpec {
    raw_normalized: String,
    core_normalized: String,
    core_tokens: Vec<String>,
    effective_role: Option<BrowserElementRole>,
    allow_role_only_fallback: bool,
    wants_submit: bool,
}

fn parse_query_spec(query: &str, explicit_role: Option<&BrowserElementRole>) -> QuerySpec {
    let raw_normalized = normalize_text(query);
    let raw_tokens: Vec<String> = raw_normalized
        .split_whitespace()
        .map(str::to_string)
        .collect();

    let implied_role = infer_role_from_query(&raw_normalized, &raw_tokens);
    let effective_role = explicit_role.cloned().or(implied_role);

    let wants_submit = raw_tokens.iter().any(|t| t == "submit");

    let core_tokens: Vec<String> = raw_tokens
        .iter()
        .filter(|t| {
            !matches!(
                t.as_str(),
                "the"
                    | "a"
                    | "an"
                    | "into"
                    | "on"
                    | "at"
                    | "for"
                    | "to"
                    | "button"
                    | "btn"
                    | "field"
                    | "box"
                    | "bar"
                    | "input"
                    | "link"
                    | "checkbox"
                    | "combobox"
                    | "dropdown"
                    | "select"
                    | "menu"
                    | "item"
                    | "textbox"
                    | "textarea"
            )
        })
        .cloned()
        .collect();

    let core_normalized = core_tokens.join(" ");

    let allow_role_only_fallback = effective_role.is_some()
        && (core_tokens.is_empty()
            || (core_tokens.len() == 1
                && matches!(
                    core_tokens[0].as_str(),
                    "search" | "email" | "password" | "message" | "chat" | "reply" | "submit"
                )));

    QuerySpec {
        raw_normalized,
        core_normalized,
        core_tokens,
        effective_role,
        allow_role_only_fallback,
        wants_submit,
    }
}

fn infer_role_from_query(raw_normalized: &str, tokens: &[String]) -> Option<BrowserElementRole> {
    let has = |w: &str| tokens.iter().any(|t| t == w);
    if has("password") || has("passcode") {
        return Some(BrowserElementRole::PasswordField);
    }
    if raw_normalized.contains("search box")
        || raw_normalized.contains("search bar")
        || raw_normalized.contains("search field")
        || raw_normalized.contains("search input")
    {
        return Some(BrowserElementRole::SearchBox);
    }
    if raw_normalized.contains("email field")
        || raw_normalized.contains("email box")
        || raw_normalized.contains("email input")
        || raw_normalized.contains("email address")
    {
        return Some(BrowserElementRole::EmailField);
    }
    if raw_normalized.contains("message field")
        || raw_normalized.contains("message box")
        || raw_normalized.contains("message input")
        || raw_normalized.contains("chat box")
        || raw_normalized.contains("reply box")
    {
        return Some(BrowserElementRole::MessageField);
    }
    if has("button") || has("btn") {
        return Some(BrowserElementRole::Button);
    }
    if has("link") {
        return Some(BrowserElementRole::Link);
    }
    if has("checkbox") {
        return Some(BrowserElementRole::Checkbox);
    }
    if has("combobox") || has("dropdown") {
        return Some(BrowserElementRole::Combobox);
    }
    if raw_normalized.contains("menu item") || has("menuitem") {
        return Some(BrowserElementRole::MenuItem);
    }
    if has("textbox") || has("textarea") || has("input") || has("field") || has("box") {
        return Some(BrowserElementRole::TextInput);
    }
    None
}

fn parse_ordinal_result_index(query: &str) -> Option<usize> {
    let norm = normalize_text(query);
    let tokens: Vec<&str> = norm.split_whitespace().collect();
    let mentions_result = tokens
        .iter()
        .any(|t| matches!(*t, "result" | "results" | "link" | "item" | "hit"));
    if !mentions_result {
        return None;
    }

    for tok in &tokens {
        let parsed = match *tok {
            "first" | "1st" | "1" => Some(1),
            "second" | "2nd" | "2" => Some(2),
            "third" | "3rd" | "3" => Some(3),
            "fourth" | "4th" | "4" => Some(4),
            "fifth" | "5th" | "5" => Some(5),
            "sixth" | "6th" | "6" => Some(6),
            "seventh" | "7th" | "7" => Some(7),
            "eighth" | "8th" | "8" => Some(8),
            "ninth" | "9th" | "9" => Some(9),
            "tenth" | "10th" | "10" => Some(10),
            other => other
                .strip_suffix("th")
                .or_else(|| other.strip_suffix("st"))
                .or_else(|| other.strip_suffix("nd"))
                .or_else(|| other.strip_suffix("rd"))
                .unwrap_or(other)
                .parse::<usize>()
                .ok(),
        };
        if parsed.is_some() {
            return parsed;
        }
    }
    None
}

fn resolve_by_result_index(
    elements: &[BrowserElement],
    hint: &BrowserElementHint,
    expected_target: &BrowserTargetIdentity,
    result_idx: usize,
) -> Result<BrowserElement, BrowserError> {
    if result_idx == 0 {
        return Err(BrowserError::ElementNotInteractable {
            element: hint.query.clone(),
            reason: "result index must be 1-based (>= 1)".to_string(),
        });
    }

    let mut valid_results = Vec::new();
    let mut cross_origin = Vec::new();
    let mut non_interactable = Vec::new();

    for elem in elements {
        let is_target_kind = match hint.role.as_ref() {
            Some(role) => role_compatible(elem, Some(role)),
            None => elem.role == BrowserElementRole::Link,
        };
        if !is_target_kind {
            continue;
        }
        if !hint.include_links && elem.role == BrowserElementRole::Link {
            continue;
        }
        if is_cross_origin_element(elem, expected_target) {
            cross_origin.push(elem.clone());
            continue;
        }
        if let Some(req_frame) = hint.frame_id.as_deref()
            && elem.frame_id != req_frame
        {
            continue;
        }
        if !elem.visible || !elem.enabled {
            non_interactable.push(elem.clone());
            continue;
        }
        valid_results.push(elem.clone());
    }

    if let Some(chosen) = valid_results.get(result_idx - 1) {
        return Ok(chosen.clone());
    }

    if valid_results.is_empty() && !cross_origin.is_empty() {
        return Err(BrowserError::CrossOriginBlocked {
            expected_origin: expected_target.origin.clone(),
            actual_origin: cross_origin[0].origin.clone(),
        });
    }

    if valid_results.is_empty() && !non_interactable.is_empty() {
        return Err(BrowserError::ElementNotInteractable {
            element: non_interactable[0].redacted_label(),
            reason: "matching result element is hidden or disabled".to_string(),
        });
    }

    Err(BrowserError::ElementNotInteractable {
        element: hint.query.clone(),
        reason: format!(
            "result index {result_idx} out of bounds (found {} matching interactable results)",
            valid_results.len()
        ),
    })
}

fn is_cross_origin_element(elem: &BrowserElement, expected_target: &BrowserTargetIdentity) -> bool {
    !elem.origin.is_empty() && elem.origin != expected_target.origin
}

fn role_compatible(elem: &BrowserElement, expected: Option<&BrowserElementRole>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    if &elem.role == expected {
        return true;
    }

    let label_blob = format!(
        "{} {} {}",
        elem.name.to_ascii_lowercase(),
        elem.placeholder.to_ascii_lowercase(),
        elem.input_type.as_deref().unwrap_or("")
    );

    match expected {
        BrowserElementRole::SearchBox => {
            matches!(
                elem.role,
                BrowserElementRole::TextInput | BrowserElementRole::Combobox
            ) && label_blob.contains("search")
        }
        BrowserElementRole::EmailField => {
            elem.role == BrowserElementRole::TextInput && label_blob.contains("email")
        }
        BrowserElementRole::MessageField => {
            elem.role == BrowserElementRole::TextInput
                && (label_blob.contains("message")
                    || label_blob.contains("reply")
                    || label_blob.contains("comment")
                    || label_blob.contains("chat"))
        }
        BrowserElementRole::PasswordField => elem.is_password,
        BrowserElementRole::TextInput => matches!(
            elem.role,
            BrowserElementRole::SearchBox
                | BrowserElementRole::EmailField
                | BrowserElementRole::MessageField
                | BrowserElementRole::PasswordField
        ),
        _ => false,
    }
}

fn element_fields_normalized(elem: &BrowserElement) -> [String; 3] {
    let name = normalize_text(&elem.name);
    let placeholder = normalize_text(&elem.placeholder);
    let text = if elem.is_password {
        String::new()
    } else {
        normalize_text(&elem.text)
    };
    [name, placeholder, text]
}

fn matches_exact(elem: &BrowserElement, spec: &QuerySpec) -> bool {
    let fields = element_fields_normalized(elem);
    if !spec.raw_normalized.is_empty() && fields.iter().any(|f| f == &spec.raw_normalized) {
        return true;
    }
    !spec.core_normalized.is_empty() && fields.iter().any(|f| f == &spec.core_normalized)
}

fn matches_partial(elem: &BrowserElement, spec: &QuerySpec) -> bool {
    if spec.core_normalized.is_empty() {
        return false;
    }
    let fields = element_fields_normalized(elem);
    fields.iter().any(|f| f.contains(&spec.core_normalized))
}

fn matches_token_subset(elem: &BrowserElement, spec: &QuerySpec) -> bool {
    if spec.core_tokens.is_empty() {
        return false;
    }
    let fields = element_fields_normalized(elem);
    let mut combined_tokens: HashSet<&str> = HashSet::new();
    for field in &fields {
        for tok in field.split_whitespace() {
            combined_tokens.insert(tok);
        }
    }
    if let Some(input_type) = elem.input_type.as_deref() {
        for tok in input_type.split_whitespace() {
            combined_tokens.insert(tok);
        }
    }

    spec.core_tokens
        .iter()
        .all(|t| combined_tokens.contains(t.as_str()))
}

fn matches_role_fallback(elem: &BrowserElement, spec: &QuerySpec) -> bool {
    if !spec.allow_role_only_fallback {
        return false;
    }
    if spec.wants_submit && elem.role == BrowserElementRole::Button {
        let fields = element_fields_normalized(elem);
        return elem.input_type.as_deref() == Some("submit")
            || fields.iter().any(|f| f.contains("submit"));
    }
    role_compatible(elem, spec.effective_role.as_ref())
}

fn element_matches_any_tier(elem: &BrowserElement, spec: &QuerySpec) -> bool {
    matches_exact(elem, spec)
        || matches_partial(elem, spec)
        || matches_token_subset(elem, spec)
        || matches_role_fallback(elem, spec)
}

fn match_tiered(
    pool: &[BrowserElement],
    spec: &QuerySpec,
    raw_query: &str,
) -> Result<Option<BrowserElement>, BrowserError> {
    let exact: Vec<BrowserElement> = pool
        .iter()
        .filter(|e| matches_exact(e, spec))
        .cloned()
        .collect();
    if let Some(res) = evaluate_tier(exact, raw_query)? {
        return Ok(Some(res));
    }

    let partial: Vec<BrowserElement> = pool
        .iter()
        .filter(|e| matches_partial(e, spec))
        .cloned()
        .collect();
    if let Some(res) = evaluate_tier(partial, raw_query)? {
        return Ok(Some(res));
    }

    let subset: Vec<BrowserElement> = pool
        .iter()
        .filter(|e| matches_token_subset(e, spec))
        .cloned()
        .collect();
    if let Some(res) = evaluate_tier(subset, raw_query)? {
        return Ok(Some(res));
    }

    let fallback: Vec<BrowserElement> = pool
        .iter()
        .filter(|e| matches_role_fallback(e, spec))
        .cloned()
        .collect();
    if let Some(res) = evaluate_tier(fallback, raw_query)? {
        return Ok(Some(res));
    }

    Ok(None)
}

fn evaluate_tier(
    matches: Vec<BrowserElement>,
    raw_query: &str,
) -> Result<Option<BrowserElement>, BrowserError> {
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches.into_iter().next().unwrap())),
        _ => {
            let labels: Vec<String> = matches
                .iter()
                .map(|c| format!("{} ({:?})", c.redacted_label(), c.role))
                .collect();
            let summary = labels.join(", ");
            warn!(
                hint = raw_query,
                count = matches.len(),
                "ambiguous browser element match"
            );
            Err(BrowserError::AmbiguousElement {
                hint: raw_query.to_string(),
                summary,
                candidates: matches,
            })
        }
    }
}

fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn collect_visible_ax_text(
    node: &AxNodeInfo,
    by_id: &HashMap<&str, &AxNodeInfo>,
    visited: &mut HashSet<String>,
    chunks: &mut Vec<String>,
) {
    if !visited.insert(node.node_id.clone()) {
        return;
    }
    if node.ignored || node.hidden || is_password_ax_node(node, None) {
        return;
    }

    let role_lower = node.raw_role.to_ascii_lowercase();
    if role_lower == "inlinetextbox" {
        return;
    }

    if role_lower == "statictext" {
        push_node_text_chunks(node, chunks);
        return;
    }

    let is_block_role = matches!(
        role_lower.as_str(),
        "heading" | "code" | "pre" | "listitem" | "blockquote"
    );
    if is_block_role && chunks.last().is_some_and(|last| last != "\n") {
        chunks.push("\n".to_string());
    }

    if node.child_ids.is_empty() {
        if role_lower != "rootwebarea" && role_lower != "webarea" {
            let prev_len = chunks.len();
            push_node_text_chunks(node, chunks);
            if chunks.len() > prev_len && is_block_role {
                chunks.push("\n".to_string());
            }
        }
        return;
    }

    let before_len = chunks.len();
    for cid in &node.child_ids {
        if let Some(child) = by_id.get(cid.as_str()) {
            collect_visible_ax_text(child, by_id, visited, chunks);
        }
    }

    // If a labeled control had children (e.g. generic icon) that emitted no text, preserve its label.
    if chunks.len() == before_len && role_lower != "rootwebarea" && role_lower != "webarea" {
        push_node_text_chunks(node, chunks);
    }
    if chunks.len() > before_len && is_block_role && chunks.last().is_some_and(|l| l != "\n") {
        chunks.push("\n".to_string());
    }
}

fn is_sensitive_browser_text(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    [
        "document.cookie",
        "set-cookie:",
        "authorization: bearer",
        "authorization: basic",
        "x-api-key:",
        "access_token=",
        "refresh_token=",
        "client_secret=",
        "-----begin ",
        "private key-----",
        "ghp_",
        "gho_",
        "github_pat_",
        "sk-proj-",
        "sk-live-",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

fn push_node_text_chunks(node: &AxNodeInfo, chunks: &mut Vec<String>) {
    let name = node.name.trim();
    if !name.is_empty() && !is_sensitive_browser_text(name) {
        chunks.push(name.to_string());
    }
    let val = node.value.trim();
    if !val.is_empty() && val != name && !is_sensitive_browser_text(val) {
        chunks.push(val.to_string());
    }
}

fn normalize_joined_text(chunks: &[String]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        if chunk == "\n" {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push(' ');
        }
        out.push_str(trimmed);
    }
    out.trim_end_matches('\n').to_string()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

/// Returns true when `url` looks like a search engine results page (SERP).
pub fn is_search_results_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    let has_query_param = parsed
        .query_pairs()
        .any(|(k, v)| matches!(k.as_ref(), "q" | "p" | "query") && !v.trim().is_empty());
    if !has_query_param {
        return false;
    }

    (host.contains("google.") && path.starts_with("/search"))
        || (host.contains("bing.com") && path.starts_with("/search"))
        || (host.contains("duckduckgo.com") && (path == "/" || path.is_empty()))
        || (host.contains("search.yahoo.com") && path.starts_with("/search"))
        || (host.contains("search.brave.com") && path.starts_with("/search"))
        || (host.contains("startpage.com") && path.contains("/search"))
        || (host.contains("ecosia.org") && path.starts_with("/search"))
        || (host.contains("kagi.com") && path.starts_with("/search"))
}

pub(crate) async fn extract_search_result_links_with_transport(
    transport: &dyn CdpTransport,
    session_id: Option<&str>,
    target: &BrowserTargetIdentity,
    token: Option<&TaskToken>,
    timeout: Duration,
) -> Result<Vec<BrowserElement>, BrowserError> {
    check_token(token, "before extract_search_result_links")?;
    let ax_resp = transport
        .send_command(
            session_id,
            "Accessibility.getFullAXTree",
            json!({}),
            token,
            timeout,
        )
        .await?;

    check_token(
        token,
        "before DOM.getDocument in extract_search_result_links",
    )?;
    let dom_resp = transport
        .send_command(
            session_id,
            "DOM.getDocument",
            json!({ "depth": 2, "pierce": true }),
            token,
            timeout,
        )
        .await?;

    let mut dom_by_backend = HashMap::new();
    let mut frame_origins = HashMap::new();
    if let Some(root) = dom_resp.get("root").filter(|v| v.is_object()) {
        let default_origin = if target.origin.is_empty() {
            root.get("documentURL")
                .and_then(Value::as_str)
                .map(extract_origin)
                .unwrap_or_default()
        } else {
            target.origin.clone()
        };
        let default_frame = root
            .get("frameId")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string();
        collect_dom_metadata(
            root,
            &default_frame,
            &default_origin,
            &mut dom_by_backend,
            &mut frame_origins,
        );
    }

    let ax_nodes = parse_ax_nodes(&ax_resp);
    let ax_by_id: HashMap<&str, &AxNodeInfo> =
        ax_nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
    let on_serp = is_search_results_url(&target.url);

    let mut primary = Vec::new();
    let mut fallback = Vec::new();
    let mut seen_keys = HashSet::new();

    for ax in &ax_nodes {
        if ax.ignored || ax.hidden {
            continue;
        }
        let role_lower = ax.raw_role.trim().to_ascii_lowercase();
        if !matches!(role_lower.as_str(), "link" | "anchor") {
            continue;
        }
        if is_inside_chrome_landmark(ax, &ax_by_id) {
            continue;
        }

        let mut dom_meta = ax
            .backend_node_id
            .filter(|id| *id > 0)
            .and_then(|id| dom_by_backend.get(&id).cloned());

        if dom_meta.is_none()
            && let Some(backend_id) = ax.backend_node_id.filter(|id| *id > 0)
        {
            check_token(
                token,
                "before DOM.describeNode in extract_search_result_links",
            )?;
            match transport
                .send_command(
                    session_id,
                    "DOM.describeNode",
                    json!({ "backendNodeId": backend_id, "depth": 1 }),
                    token,
                    timeout,
                )
                .await
            {
                Ok(desc) => {
                    if let Some(node) = desc.get("node").filter(|v| v.is_object()) {
                        let meta = parse_single_dom_node(
                            node,
                            ax.frame_id.as_deref().unwrap_or("main"),
                            &target.origin,
                        );
                        if !meta.frame_id.is_empty() && !meta.origin.is_empty() {
                            frame_origins
                                .entry(meta.frame_id.clone())
                                .or_insert_with(|| meta.origin.clone());
                        }
                        dom_meta = Some(meta);
                    }
                }
                Err(err @ (BrowserError::Cancelled(_) | BrowserError::Disconnected(_))) => {
                    return Err(err);
                }
                Err(_) => {}
            }
        }

        let href_opt = dom_meta
            .as_ref()
            .and_then(|d| d.attributes.get("href"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());

        if let Some(href) = href_opt {
            let lower_href = href.to_ascii_lowercase();
            if lower_href == "#"
                || lower_href.starts_with("javascript:")
                || lower_href.starts_with("mailto:")
                || lower_href.starts_with("tel:")
            {
                continue;
            }
        }

        let mut box_rect: Option<(f64, f64, f64, f64)> = None;
        let mut box_visible = !ax.ignored && !ax.hidden;
        if box_visible && let Some(backend_id) = ax.backend_node_id.filter(|id| *id > 0) {
            check_token(
                token,
                "before DOM.getBoxModel in extract_search_result_links",
            )?;
            match transport
                .send_command(
                    session_id,
                    "DOM.getBoxModel",
                    json!({ "backendNodeId": backend_id }),
                    token,
                    timeout,
                )
                .await
            {
                Ok(val) => {
                    if let Some(model) = val.get("model").filter(|v| v.is_object()) {
                        if let Some(rect) = parse_box_model_rect(model) {
                            if rect.2 <= 0.0 || rect.3 <= 0.0 {
                                box_visible = false;
                            } else {
                                box_rect = Some(rect);
                            }
                        } else {
                            box_visible = false;
                        }
                    }
                }
                Err(BrowserError::ProtocolError { .. }) => {
                    box_visible = false;
                }
                Err(err) => return Err(err),
            }
        }

        let elem = build_browser_element(
            ax,
            dom_meta.as_ref(),
            &ax_by_id,
            &frame_origins,
            target,
            box_rect,
            box_visible,
        );
        if !elem.visible || !elem.enabled {
            continue;
        }

        let chrome_label = is_serp_chrome_label(&elem.name) || is_serp_chrome_label(&elem.text);
        if chrome_label {
            continue;
        }
        if elem.name.trim().is_empty() && elem.text.trim().is_empty() {
            continue;
        }

        let external_ok = match (on_serp, href_opt) {
            (true, Some(href)) => is_external_non_chrome_href(href, &target.url),
            (true, None) => true,
            (false, Some(href)) => is_http_href(href, &target.url),
            (false, None) => true,
        };
        if !external_ok {
            continue;
        }

        let dedup_key = if let Some(href) = href_opt {
            format!("href:{}", href.trim_end_matches('/'))
        } else if elem.backend_node_id > 0 {
            format!("be:{}", elem.backend_node_id)
        } else {
            format!("ax:{}", ax.node_id)
        };
        if !seen_keys.insert(dedup_key) {
            continue;
        }

        if has_heading_association(ax, &ax_by_id) {
            primary.push(elem);
        } else {
            fallback.push(elem);
        }
    }

    if !primary.is_empty() {
        Ok(primary)
    } else {
        Ok(fallback)
    }
}

fn is_inside_chrome_landmark(ax: &AxNodeInfo, ax_by_id: &HashMap<&str, &AxNodeInfo>) -> bool {
    let mut cur_parent = ax.parent_id.as_deref();
    for _ in 0..32 {
        let Some(pid) = cur_parent else {
            break;
        };
        let Some(parent) = ax_by_id.get(pid) else {
            break;
        };
        let role_lower = parent.raw_role.trim().to_ascii_lowercase();
        if matches!(
            role_lower.as_str(),
            "navigation"
                | "banner"
                | "contentinfo"
                | "menubar"
                | "tablist"
                | "complementary"
                | "menu"
                | "toolbar"
                | "dialog"
                | "alertdialog"
                | "search"
                | "status"
        ) {
            return true;
        }
        cur_parent = parent.parent_id.as_deref();
    }
    false
}

fn has_heading_association(ax: &AxNodeInfo, ax_by_id: &HashMap<&str, &AxNodeInfo>) -> bool {
    // Check ancestors (Bing/DuckDuckGo: <h2><a href="...">Title</a></h2>)
    let mut cur_parent = ax.parent_id.as_deref();
    for _ in 0..4 {
        let Some(pid) = cur_parent else {
            break;
        };
        let Some(parent) = ax_by_id.get(pid) else {
            break;
        };
        if parent.raw_role.trim().eq_ignore_ascii_case("heading") {
            return true;
        }
        cur_parent = parent.parent_id.as_deref();
    }

    // Check descendants (Google: <a href="..."><h3>Result Title</h3></a>)
    let mut stack: Vec<(&str, u8)> = ax.child_ids.iter().map(|id| (id.as_str(), 1)).collect();
    while let Some((cid, depth)) = stack.pop() {
        let Some(child) = ax_by_id.get(cid) else {
            continue;
        };
        if child.raw_role.trim().eq_ignore_ascii_case("heading") {
            return true;
        }
        if depth < 4 {
            for next in &child.child_ids {
                stack.push((next.as_str(), depth + 1));
            }
        }
    }
    false
}

fn is_serp_chrome_label(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sign in"
            | "log in"
            | "login"
            | "images"
            | "videos"
            | "news"
            | "maps"
            | "shopping"
            | "books"
            | "flights"
            | "finance"
            | "more"
            | "tools"
            | "settings"
            | "privacy"
            | "terms"
            | "help"
            | "feedback"
            | "next"
            | "previous"
            | "prev"
            | "all"
            | "web"
            | "short videos"
            | "perspectives"
            | "forums"
            | "skip to main content"
            | "accessibility help"
            | "search settings"
            | "change to english"
    )
}

fn is_http_href(href: &str, page_url: &str) -> bool {
    let resolved = url::Url::parse(page_url)
        .ok()
        .and_then(|base| base.join(href).ok())
        .or_else(|| url::Url::parse(href).ok());
    resolved.is_some_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn is_external_non_chrome_href(href: &str, page_url: &str) -> bool {
    let Ok(base) = url::Url::parse(page_url.trim()) else {
        return is_http_href(href, page_url);
    };
    let resolved = base.join(href).ok().or_else(|| url::Url::parse(href).ok());
    let Some(target_url) = resolved else {
        return false;
    };
    if !matches!(target_url.scheme(), "http" | "https") {
        return false;
    }

    let base_host = base.host_str().unwrap_or("").to_ascii_lowercase();
    let target_host = target_url.host_str().unwrap_or("").to_ascii_lowercase();
    let target_path = target_url.path().to_ascii_lowercase();

    // Google redirect wrappers like /url?q=https://example.com/... point to external results.
    if base_host.contains("google.")
        && target_host == base_host
        && target_path == "/url"
        && target_url
            .query_pairs()
            .any(|(k, v)| k == "q" && (v.starts_with("http://") || v.starts_with("https://")))
    {
        return true;
    }

    if target_host == base_host {
        return false;
    }

    let is_chrome_subdomain = [
        "accounts.google.",
        "support.google.",
        "policies.google.",
        "maps.google.",
        "myaccount.google.",
        "preferences.google.",
        "translate.google.",
        "login.live.com",
        "account.microsoft.com",
        "go.microsoft.com",
        "support.microsoft.com",
    ]
    .iter()
    .any(|prefix| target_host.starts_with(prefix));

    !is_chrome_subdomain
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::models::MockCdpTransport;
    use crate::execution::cancellation::CancellationController;

    fn sample_target() -> BrowserTargetIdentity {
        BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: Some("sess-1".to_string()),
            origin: "https://example.com".to_string(),
            url: "https://example.com/form".to_string(),
            title: "Example Form".to_string(),
        }
    }

    fn make_element(
        id: i64,
        role: BrowserElementRole,
        name: &str,
        placeholder: &str,
        origin: &str,
    ) -> BrowserElement {
        let is_password = role == BrowserElementRole::PasswordField;
        BrowserElement {
            element_id: format!("be-{id}"),
            backend_node_id: id,
            ax_node_id: Some(format!("ax-{id}")),
            frame_id: "main".to_string(),
            origin: origin.to_string(),
            target_id: "tab-1".to_string(),
            role: role.clone(),
            tag: match role {
                BrowserElementRole::Button => "button".to_string(),
                BrowserElementRole::Link => "a".to_string(),
                BrowserElementRole::MessageField => "textarea".to_string(),
                _ => "input".to_string(),
            },
            name: name.to_string(),
            text: String::new(),
            placeholder: placeholder.to_string(),
            input_type: match role {
                BrowserElementRole::PasswordField => Some("password".to_string()),
                BrowserElementRole::EmailField => Some("email".to_string()),
                BrowserElementRole::SearchBox => Some("search".to_string()),
                _ => None,
            },
            enabled: true,
            editable: matches!(
                role,
                BrowserElementRole::SearchBox
                    | BrowserElementRole::TextInput
                    | BrowserElementRole::EmailField
                    | BrowserElementRole::PasswordField
                    | BrowserElementRole::MessageField
            ),
            visible: true,
            is_password,
            focused: false,
            rect: Some((10.0, 20.0, 200.0, 36.0)),
        }
    }

    #[tokio::test]
    async fn discovers_controls_from_ax_tree_and_dom_and_enforces_no_js() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    {
                        "nodeId": "1",
                        "role": { "value": "RootWebArea" },
                        "name": { "value": "Example" }
                    },
                    {
                        "nodeId": "2",
                        "role": { "value": "searchbox" },
                        "name": { "value": "Search" },
                        "backendDOMNodeId": 10,
                        "properties": [
                            { "name": "editable", "value": { "value": "plaintext" } },
                            { "name": "focusable", "value": { "value": true } }
                        ]
                    },
                    {
                        "nodeId": "3",
                        "role": { "value": "textbox" },
                        "name": { "value": "Work Email" },
                        "backendDOMNodeId": 11,
                        "properties": [
                            { "name": "editable", "value": { "value": true } }
                        ]
                    },
                    {
                        "nodeId": "4",
                        "role": { "value": "textbox" },
                        "name": { "value": "Password" },
                        "value": { "value": "super-secret-value" },
                        "backendDOMNodeId": 12,
                        "properties": [
                            { "name": "editable", "value": { "value": true } }
                        ]
                    },
                    {
                        "nodeId": "5",
                        "role": { "value": "textbox" },
                        "name": { "value": "Message" },
                        "backendDOMNodeId": 13,
                        "properties": [
                            { "name": "editable", "value": { "value": true } },
                            { "name": "multiline", "value": { "value": true } }
                        ]
                    },
                    {
                        "nodeId": "6",
                        "role": { "value": "button" },
                        "name": { "value": "Continue" },
                        "backendDOMNodeId": 14
                    }
                ]
            })),
        );
        mock.push_response(
            "DOM.getDocument",
            Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "documentURL": "https://example.com/form",
                    "frameId": "main",
                    "children": [
                        { "backendNodeId": 10, "localName": "input", "attributes": ["type", "search", "placeholder", "Search docs"] },
                        { "backendNodeId": 11, "localName": "input", "attributes": ["type", "email", "placeholder", "you@example.com"] },
                        { "backendNodeId": 12, "localName": "input", "attributes": ["type", "password"] },
                        { "backendNodeId": 13, "localName": "textarea", "attributes": ["placeholder", "Type a message"] },
                        { "backendNodeId": 14, "localName": "button", "attributes": ["type", "submit"] }
                    ]
                }
            })),
        );

        let discovery = BrowserElementDiscovery::new(mock.clone());
        let target = sample_target();
        let elements = discovery
            .discover_elements(Some("sess-1"), &target, None, Duration::from_secs(2))
            .await
            .expect("discovery should succeed");

        assert_eq!(elements.len(), 5);
        assert_eq!(elements[0].role, BrowserElementRole::SearchBox);
        assert_eq!(elements[0].placeholder, "Search docs");
        assert_eq!(elements[1].role, BrowserElementRole::EmailField);
        assert_eq!(elements[2].role, BrowserElementRole::PasswordField);
        assert!(elements[2].is_password);
        assert!(
            elements[2].text.is_empty(),
            "password value must never be stored in BrowserElement.text"
        );
        assert_eq!(elements[2].redacted_label(), "<password field id=be-12>");
        assert_eq!(elements[3].role, BrowserElementRole::MessageField);
        assert_eq!(elements[4].role, BrowserElementRole::Button);

        let commands = mock.take_commands();
        assert!(
            !commands
                .iter()
                .any(|(_, m, _)| m == "Runtime.evaluate" || m == "Runtime.callFunctionOn")
        );
    }

    #[tokio::test]
    async fn handles_minimal_ax_only_mock_and_resolves_natural_language_hints() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    { "nodeId": "1", "role": { "value": "searchbox" }, "name": { "value": "Search web" }, "backendDOMNodeId": 21, "editable": true },
                    { "nodeId": "2", "role": { "value": "textbox" }, "name": { "value": "Email" }, "backendDOMNodeId": 22, "editable": true },
                    { "nodeId": "3", "role": { "value": "textbox" }, "name": { "value": "Message" }, "backendDOMNodeId": 23, "editable": true },
                    { "nodeId": "4", "role": { "value": "button" }, "name": { "value": "Submit" }, "backendDOMNodeId": 24 },
                    { "nodeId": "5", "role": { "value": "button" }, "name": { "value": "Continue" }, "backendDOMNodeId": 25 },
                    { "nodeId": "6", "role": { "value": "link" }, "name": { "value": "First Result Link" }, "backendDOMNodeId": 26 },
                    { "nodeId": "7", "role": { "value": "link" }, "name": { "value": "Second Result Link" }, "backendDOMNodeId": 27 }
                ]
            })),
        );

        let discovery = BrowserElementDiscovery::new(mock);
        let target = sample_target();
        let elements = discovery
            .discover_elements(Some("sess-1"), &target, None, Duration::from_secs(2))
            .await
            .expect("minimal AX-only mock should succeed");

        let search = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("search box"),
            &target,
        )
        .unwrap();
        assert_eq!(search.backend_node_id, 21);

        let email = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("email field"),
            &target,
        )
        .unwrap();
        assert_eq!(email.backend_node_id, 22);

        let message = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("message field"),
            &target,
        )
        .unwrap();
        assert_eq!(message.backend_node_id, 23);

        let submit = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("submit button"),
            &target,
        )
        .unwrap();
        assert_eq!(submit.backend_node_id, 24);

        let cont = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("continue button"),
            &target,
        )
        .unwrap();
        assert_eq!(cont.backend_node_id, 25);

        let first = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("the first result"),
            &target,
        )
        .unwrap();
        assert_eq!(first.backend_node_id, 26);

        let second =
            resolve_elements(&elements, &BrowserElementHint::for_result_index(2), &target).unwrap();
        assert_eq!(second.backend_node_id, 27);
    }

    #[test]
    fn refuses_to_guess_on_ambiguous_controls_and_redacts_password_labels() {
        let target = sample_target();
        let elements = vec![
            make_element(
                1,
                BrowserElementRole::Button,
                "Continue",
                "",
                "https://example.com",
            ),
            make_element(
                2,
                BrowserElementRole::Button,
                "Continue",
                "",
                "https://example.com",
            ),
            make_element(
                3,
                BrowserElementRole::PasswordField,
                "Secret1",
                "",
                "https://example.com",
            ),
            make_element(
                4,
                BrowserElementRole::PasswordField,
                "Secret2",
                "",
                "https://example.com",
            ),
        ];

        let err = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("continue button"),
            &target,
        )
        .expect_err("ambiguous buttons must error");
        match err {
            BrowserError::AmbiguousElement {
                candidates,
                summary,
                ..
            } => {
                assert_eq!(candidates.len(), 2);
                assert!(summary.contains("Continue"));
            }
            other => panic!("expected AmbiguousElement, got {other:?}"),
        }

        // Password fields blocked by default
        let blocked = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("password field"),
            &target,
        )
        .expect_err("password field should be blocked by default");
        assert!(matches!(
            blocked,
            BrowserError::ElementNotInteractable { .. }
        ));

        // When allowed, multiple password fields produce AmbiguousElement with redacted labels
        let mut pw_hint = BrowserElementHint::for_query("password field");
        pw_hint.allow_password_fields = true;
        let pw_err = resolve_elements(&elements, &pw_hint, &target)
            .expect_err("multiple password fields must be ambiguous");
        match pw_err {
            BrowserError::AmbiguousElement {
                summary,
                candidates,
                ..
            } => {
                assert_eq!(candidates.len(), 2);
                assert!(summary.contains("<password field id=be-3>"));
                assert!(summary.contains("<password field id=be-4>"));
                assert!(!summary.contains("Secret1"));
                assert!(!summary.contains("Secret2"));
            }
            other => panic!("expected AmbiguousElement, got {other:?}"),
        }
    }

    #[test]
    fn rejects_cross_origin_mismatched_frame_hidden_and_disabled_elements() {
        let target = sample_target();
        let mut hidden_btn = make_element(
            1,
            BrowserElementRole::Button,
            "Hidden Action",
            "",
            "https://example.com",
        );
        hidden_btn.visible = false;

        let mut disabled_btn = make_element(
            2,
            BrowserElementRole::Button,
            "Disabled Action",
            "",
            "https://example.com",
        );
        disabled_btn.enabled = false;

        let cross_origin = make_element(
            3,
            BrowserElementRole::Button,
            "Pay Now",
            "",
            "https://evil.example.net",
        );

        let mut wrong_frame = make_element(
            4,
            BrowserElementRole::Button,
            "Frame Submit",
            "",
            "https://example.com",
        );
        wrong_frame.frame_id = "subframe-2".to_string();

        let elements = vec![hidden_btn, disabled_btn, cross_origin, wrong_frame];

        assert!(matches!(
            resolve_elements(
                &elements,
                &BrowserElementHint::for_query("Hidden Action"),
                &target
            ),
            Err(BrowserError::ElementNotInteractable { .. })
        ));
        assert!(matches!(
            resolve_elements(
                &elements,
                &BrowserElementHint::for_query("Disabled Action"),
                &target
            ),
            Err(BrowserError::ElementNotInteractable { .. })
        ));
        assert!(matches!(
            resolve_elements(
                &elements,
                &BrowserElementHint::for_query("Pay Now"),
                &target
            ),
            Err(BrowserError::CrossOriginBlocked { .. })
        ));

        let mut frame_hint = BrowserElementHint::for_query("Frame Submit");
        frame_hint.frame_id = Some("main".to_string());
        assert!(matches!(
            resolve_elements(&elements, &frame_hint, &target),
            Err(BrowserError::ElementNotInteractable { .. })
        ));
    }

    #[tokio::test]
    async fn revalidate_element_rejects_stale_hidden_disabled_and_cross_origin() {
        let target = sample_target();
        let elem = make_element(
            55,
            BrowserElementRole::Button,
            "Submit",
            "",
            "https://example.com",
        );

        // 1. Valid element passes and updates rect
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "DOM.describeNode",
            Ok(json!({
                "node": {
                    "backendNodeId": 55,
                    "localName": "button",
                    "frameId": "main",
                    "documentURL": "https://example.com/form",
                    "attributes": ["type", "submit"]
                }
            })),
        );
        mock.push_response(
            "DOM.getBoxModel",
            Ok(json!({
                "model": {
                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 60.0, 10.0, 60.0],
                    "width": 100.0,
                    "height": 40.0
                }
            })),
        );
        let refreshed = revalidate_element(
            mock.as_ref(),
            Some("sess-1"),
            &elem,
            &target,
            None,
            Duration::from_secs(1),
        )
        .await
        .expect("valid element should revalidate");
        assert_eq!(refreshed.rect, Some((10.0, 20.0, 100.0, 40.0)));

        // 2. Detached / stale DOM node
        let stale_mock = Arc::new(MockCdpTransport::new());
        stale_mock.push_response(
            "DOM.describeNode",
            Err(BrowserError::ProtocolError {
                method: "DOM.describeNode".to_string(),
                code: -32000,
                message: "No node with given id found".to_string(),
            }),
        );
        let stale_err = revalidate_element(
            stale_mock.as_ref(),
            Some("sess-1"),
            &elem,
            &target,
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(stale_err, BrowserError::StaleElement { .. }));

        // 3. Disabled in DOM
        let disabled_mock = Arc::new(MockCdpTransport::new());
        disabled_mock.push_response(
            "DOM.describeNode",
            Ok(json!({
                "node": {
                    "backendNodeId": 55,
                    "localName": "button",
                    "attributes": ["disabled", ""]
                }
            })),
        );
        let dis_err = revalidate_element(
            disabled_mock.as_ref(),
            Some("sess-1"),
            &elem,
            &target,
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            dis_err,
            BrowserError::ElementNotInteractable { .. }
        ));

        // 4. Hidden / no box model
        let hidden_mock = Arc::new(MockCdpTransport::new());
        hidden_mock.push_response(
            "DOM.describeNode",
            Ok(json!({
                "node": { "backendNodeId": 55, "localName": "button", "attributes": [] }
            })),
        );
        hidden_mock.push_response(
            "DOM.getBoxModel",
            Err(BrowserError::ProtocolError {
                method: "DOM.getBoxModel".to_string(),
                code: -32000,
                message: "Could not compute box model".to_string(),
            }),
        );
        let hid_err = revalidate_element(
            hidden_mock.as_ref(),
            Some("sess-1"),
            &elem,
            &target,
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            hid_err,
            BrowserError::ElementNotInteractable { .. }
        ));

        // 5. Cross-origin frame
        let cross_elem = make_element(
            56,
            BrowserElementRole::Button,
            "Pay",
            "",
            "https://other.example",
        );
        let cross_mock = Arc::new(MockCdpTransport::new());
        let cross_err = revalidate_element(
            cross_mock.as_ref(),
            Some("sess-1"),
            &cross_elem,
            &target,
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(cross_err, BrowserError::CrossOriginBlocked { .. }));

        // 6. Cancelled token rejected immediately
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);
        cancel.cancel_active("stop");
        let cancel_err = revalidate_element(
            cross_mock.as_ref(),
            Some("sess-1"),
            &elem,
            &target,
            Some(&token),
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(cancel_err, BrowserError::Cancelled(_)));
    }

    #[tokio::test]
    async fn read_page_text_extracts_visible_ax_text_bounded_and_excludes_passwords() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    { "nodeId": "0", "role": { "value": "RootWebArea" }, "name": { "value": "Page" }, "childIds": ["1", "2", "3", "4"] },
                    { "nodeId": "1", "parentId": "0", "role": { "value": "StaticText" }, "name": { "value": "Welcome back" } },
                    { "nodeId": "2", "parentId": "0", "role": { "value": "StaticText" }, "name": { "value": "Hidden secret" }, "ignored": true },
                    { "nodeId": "3", "parentId": "0", "role": { "value": "password" }, "name": { "value": "Password" }, "value": { "value": "hunter2" } },
                    { "nodeId": "4", "parentId": "0", "role": { "value": "StaticText" }, "name": { "value": "Sign in to continue." } }
                ]
            })),
        );

        let text = read_page_text(
            mock.as_ref(),
            Some("sess-1"),
            24,
            None,
            Duration::from_secs(1),
        )
        .await
        .expect("read_page_text should succeed");
        assert!(!text.contains("Hidden secret"));
        assert!(!text.contains("hunter2"));
        assert!(text.starts_with("Welcome back Sign in"));
        assert!(text.chars().count() <= 24);
    }

    #[tokio::test]
    async fn discovers_cross_origin_iframe_and_blocks_interaction() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    {
                        "nodeId": "1",
                        "role": { "value": "button" },
                        "name": { "value": "Embedded Pay" },
                        "backendDOMNodeId": 99,
                        "frameId": "iframe-ad"
                    }
                ]
            })),
        );
        mock.push_response(
            "DOM.getDocument",
            Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "documentURL": "https://example.com/checkout",
                    "frameId": "main",
                    "children": [
                        {
                            "backendNodeId": 98,
                            "localName": "iframe",
                            "frameId": "main",
                            "contentDocument": {
                                "backendNodeId": 97,
                                "documentURL": "https://untrusted-frame.example/pay",
                                "frameId": "iframe-ad",
                                "children": [
                                    { "backendNodeId": 99, "localName": "button", "attributes": [] }
                                ]
                            }
                        }
                    ]
                }
            })),
        );

        let discovery = BrowserElementDiscovery::new(mock);
        let target = sample_target();
        let elements = discovery
            .discover_elements(Some("sess-1"), &target, None, Duration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].frame_id, "iframe-ad");
        assert_eq!(elements[0].origin, "https://untrusted-frame.example");

        let err = resolve_elements(
            &elements,
            &BrowserElementHint::for_query("Embedded Pay"),
            &target,
        )
        .unwrap_err();
        assert!(matches!(err, BrowserError::CrossOriginBlocked { .. }));
    }

    #[tokio::test]
    async fn prunes_nested_p_and_text_inside_contenteditable_composer() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    {
                        "nodeId": "root",
                        "role": { "value": "RootWebArea" },
                        "childIds": ["composer"]
                    },
                    {
                        "nodeId": "composer",
                        "parentId": "root",
                        "role": { "value": "generic" },
                        "name": { "value": "Ask anything" },
                        "backendDOMNodeId": 100,
                        "frameId": "main",
                        "editable": true,
                        "focusable": true,
                        "childIds": ["inner_p"],
                        "properties": [
                            { "name": "editable", "value": { "value": "richtext" } },
                            { "name": "focusable", "value": { "value": true } }
                        ]
                    },
                    {
                        "nodeId": "inner_p",
                        "parentId": "composer",
                        "role": { "value": "paragraph" },
                        "name": { "value": "" },
                        "backendDOMNodeId": 101,
                        "frameId": "main",
                        "editable": true,
                        "childIds": ["inner_text"],
                        "properties": [
                            { "name": "editable", "value": { "value": "richtext" } }
                        ]
                    },
                    {
                        "nodeId": "inner_text",
                        "parentId": "inner_p",
                        "role": { "value": "StaticText" },
                        "name": { "value": "hello" },
                        "backendDOMNodeId": 102,
                        "frameId": "main",
                        "editable": true
                    }
                ]
            })),
        );
        mock.push_response(
            "DOM.getDocument",
            Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "documentURL": "https://chatgpt.com/",
                    "frameId": "main",
                    "children": [
                        {
                            "backendNodeId": 100,
                            "localName": "div",
                            "attributes": ["id", "prompt-textarea", "contenteditable", "true"],
                            "children": [
                                {
                                    "backendNodeId": 101,
                                    "localName": "p",
                                    "attributes": [],
                                    "children": [
                                        { "backendNodeId": 102, "nodeName": "#text", "localName": "" }
                                    ]
                                }
                            ]
                        }
                    ]
                }
            })),
        );
        mock.push_response(
            "DOM.getBoxModel",
            Ok(json!({
                "model": { "content": [200.0, 500.0, 800.0, 500.0, 800.0, 560.0, 200.0, 560.0] }
            })),
        );

        let discovery = BrowserElementDiscovery::new(mock);
        let target = BrowserTargetIdentity {
            target_id: "tab-1".to_string(),
            session_id: Some("sess-1".to_string()),
            origin: "https://chatgpt.com".to_string(),
            url: "https://chatgpt.com/".to_string(),
            title: "ChatGPT".to_string(),
        };
        let elements = discovery
            .discover_elements(Some("sess-1"), &target, None, Duration::from_secs(1))
            .await
            .expect("discovery should succeed");

        let editable: Vec<_> = elements.iter().filter(|e| e.editable).collect();
        assert_eq!(
            editable.len(),
            1,
            "expected single composer, got {:?}",
            editable
        );
        assert_eq!(editable[0].backend_node_id, 100);
        assert!(editable[0].editable);
    }

    #[tokio::test]
    async fn read_page_text_preserves_code_list_lines_and_strips_cookie_token_leaks() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.push_response(
            "Accessibility.getFullAXTree",
            Ok(json!({
                "nodes": [
                    { "nodeId": "0", "role": { "value": "RootWebArea" }, "name": { "value": "Install Docs" }, "childIds": ["1", "2", "3", "4"] },
                    { "nodeId": "1", "parentId": "0", "role": { "value": "heading" }, "name": { "value": "Installation instructions" } },
                    { "nodeId": "2", "parentId": "0", "role": { "value": "code" }, "name": { "value": "rustup update stable" } },
                    { "nodeId": "3", "parentId": "0", "role": { "value": "listitem" }, "name": { "value": "cargo install vca" } },
                    { "nodeId": "4", "parentId": "0", "role": { "value": "StaticText" }, "name": { "value": "Authorization: Bearer secret-jwt-token-123" } }
                ]
            })),
        );

        let text = read_page_text(
            mock.as_ref(),
            Some("sess-1"),
            2000,
            None,
            Duration::from_secs(1),
        )
        .await
        .expect("read_page_text should succeed");
        assert!(text.contains("Installation instructions"));
        assert!(text.contains("rustup update stable\n"));
        assert!(text.contains("cargo install vca"));
        assert!(!text.contains("secret-jwt-token-123"));
    }

    #[tokio::test]
    async fn extract_search_result_links_skips_chrome_nav_and_prioritizes_heading_results() {
        let mock = Arc::new(MockCdpTransport::new());
        mock.set_handler(|_sid, method, params| match method {
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    { "nodeId": "root", "role": { "value": "RootWebArea" }, "name": { "value": "rust - Google Search" }, "childIds": ["nav", "main", "footer"] },
                    { "nodeId": "nav", "parentId": "root", "role": { "value": "navigation" }, "childIds": ["n1", "n2"] },
                    { "nodeId": "n1", "parentId": "nav", "role": { "value": "link" }, "name": { "value": "Images" }, "backendDOMNodeId": 10 },
                    { "nodeId": "n2", "parentId": "nav", "role": { "value": "link" }, "name": { "value": "Sign in" }, "backendDOMNodeId": 11 },
                    { "nodeId": "main", "parentId": "root", "role": { "value": "main" }, "childIds": ["chrome_link", "r1_link", "r2_heading", "dup_r1"] },
                    { "nodeId": "chrome_link", "parentId": "main", "role": { "value": "link" }, "name": { "value": "Search settings" }, "backendDOMNodeId": 12 },
                    { "nodeId": "r1_link", "parentId": "main", "role": { "value": "link" }, "name": { "value": "The Rust Programming Language" }, "childIds": ["r1_h3"], "backendDOMNodeId": 20 },
                    { "nodeId": "r1_h3", "parentId": "r1_link", "role": { "value": "heading" }, "name": { "value": "The Rust Programming Language" } },
                    { "nodeId": "r2_heading", "parentId": "main", "role": { "value": "heading" }, "childIds": ["r2_link"] },
                    { "nodeId": "r2_link", "parentId": "r2_heading", "role": { "value": "link" }, "name": { "value": "Rust Book" }, "backendDOMNodeId": 21 },
                    { "nodeId": "dup_r1", "parentId": "main", "role": { "value": "link" }, "name": { "value": "Rust Home" }, "childIds": ["dup_h3"], "backendDOMNodeId": 22 },
                    { "nodeId": "dup_h3", "parentId": "dup_r1", "role": { "value": "heading" }, "name": { "value": "Rust Home" } },
                    { "nodeId": "footer", "parentId": "root", "role": { "value": "contentinfo" }, "childIds": ["f1"] },
                    { "nodeId": "f1", "parentId": "footer", "role": { "value": "link" }, "name": { "value": "Privacy" }, "backendDOMNodeId": 30 }
                ]
            })),
            "DOM.getDocument" => Ok(json!({
                "root": {
                    "nodeId": 1,
                    "backendNodeId": 1,
                    "documentURL": "https://www.google.com/search?q=rust",
                    "frameId": "main",
                    "children": []
                }
            })),
            "DOM.describeNode" => {
                let id = params["backendNodeId"].as_i64().unwrap_or(0);
                let href = match id {
                    10 => "https://www.google.com/imghp",
                    11 => "https://accounts.google.com/ServiceLogin",
                    12 => "https://www.google.com/preferences",
                    20 | 22 => "https://www.rust-lang.org/",
                    21 => "https://doc.rust-lang.org/book/",
                    30 => "https://policies.google.com/privacy",
                    _ => "",
                };
                Ok(json!({
                    "node": {
                        "localName": "a",
                        "attributes": ["href", href]
                    }
                }))
            }
            "DOM.getBoxModel" => Ok(json!({
                "model": { "content": [10.0, 10.0, 210.0, 10.0, 210.0, 34.0, 10.0, 34.0] }
            })),
            other => panic!("unexpected CDP method '{other}'"),
        });

        let discovery = BrowserElementDiscovery::new(mock.clone());
        let target = BrowserTargetIdentity {
            target_id: "tab-serp".to_string(),
            session_id: Some("sess-1".to_string()),
            origin: "https://www.google.com".to_string(),
            url: "https://www.google.com/search?q=rust".to_string(),
            title: "rust - Google Search".to_string(),
        };

        assert!(is_search_results_url(&target.url));
        assert!(!is_search_results_url("https://www.rust-lang.org/"));

        let results = discovery
            .extract_search_result_links(Some("sess-1"), &target, None, Duration::from_secs(2))
            .await
            .expect("extract_search_result_links should succeed");

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "The Rust Programming Language");
        assert_eq!(results[1].name, "Rust Book");
        assert!(
            !mock
                .take_commands()
                .iter()
                .any(|(_, m, _)| m == "Runtime.evaluate")
        );
    }
}
