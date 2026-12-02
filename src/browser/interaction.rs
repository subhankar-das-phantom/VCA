//! Owned by Phase 5 Agent E (Safe CDP element focus, typing, clicking, scroll, and adversarial guards).

use crate::browser::discovery::BrowserElementDiscovery;
use crate::browser::errors::BrowserError;
use crate::browser::models::{
    BrowserElement, BrowserElementHint, BrowserOperationResult, BrowserTab, BrowserTargetIdentity,
    CdpTransport, extract_origin, redact_sensitive_text,
};
use crate::browser::targets::BrowserTargetManager;
use crate::execution::cancellation::TaskToken;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info};

/// Executes safe, pre-verified CDP interactions (`DOM`, `Accessibility`, `Input`) without ever
/// evaluating arbitrary JavaScript (`Runtime.evaluate`, `Runtime.callFunctionOn`, etc.).
#[derive(Clone)]
pub struct BrowserInteractor {
    transport: Arc<dyn CdpTransport>,
    targets: BrowserTargetManager,
    discovery: BrowserElementDiscovery,
    op_timeout: Duration,
}

impl std::fmt::Debug for BrowserInteractor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserInteractor")
            .field("connection_state", &self.transport.connection_state())
            .field("op_timeout", &self.op_timeout)
            .finish()
    }
}

impl BrowserInteractor {
    pub fn new(transport: Arc<dyn CdpTransport>, op_timeout: Duration) -> Self {
        let targets = BrowserTargetManager::new(Arc::clone(&transport));
        let discovery = BrowserElementDiscovery::new(Arc::clone(&transport));
        Self {
            transport,
            targets,
            discovery,
            op_timeout,
        }
    }

    pub fn transport(&self) -> &Arc<dyn CdpTransport> {
        &self.transport
    }

    pub fn targets(&self) -> &BrowserTargetManager {
        &self.targets
    }

    pub fn discovery(&self) -> &BrowserElementDiscovery {
        &self.discovery
    }

    pub fn op_timeout(&self) -> Duration {
        self.op_timeout
    }

    /// Resolves and revalidates a control, verifies live target identity, and calls `DOM.focus`.
    pub async fn focus_element(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let (live_target, revalidated) = self
            .prepare_verified_element(session_id, expected_target, hint, token)
            .await?;

        self.focus_dom_backend_node(session_id, &revalidated, "in focus_element", token)
            .await?;

        let label = revalidated.redacted_label();
        info!(
            target_id = %live_target.target_id,
            element = %label,
            "focused browser element via CDP DOM.focus"
        );

        Ok(BrowserOperationResult {
            operation: "focus_element".to_string(),
            tab: Some(tab_from_identity(&live_target, true)),
            matched_element: Some(revalidated),
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("Focused '{label}'"),
        })
    }

    /// Resolves, revalidates, focuses, and types sanitized text into an editable control via `Input.insertText`.
    ///
    /// Never emits newline/CR/LF characters or implicit `Enter` submission, and never logs password contents.
    pub async fn type_into_element(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        text: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let (_, mut revalidated) = self
            .prepare_verified_element(session_id, expected_target, hint, token)
            .await?;

        if !revalidated.editable || !revalidated.enabled || !revalidated.visible {
            return Err(BrowserError::ElementNotInteractable {
                element: revalidated.redacted_label(),
                reason: "element is not editable, enabled, and visible".to_string(),
            });
        }

        if revalidated.is_password {
            revalidated.text.clear();
            if !hint.allow_password_fields {
                return Err(BrowserError::ElementNotInteractable {
                    element: revalidated.redacted_label(),
                    reason:
                        "password field interaction is blocked unless allow_password_fields is enabled"
                            .to_string(),
                });
            }
        }

        let sanitized = sanitize_text_for_typing(text);

        self.scroll_into_view_best_effort(session_id, &revalidated, token)
            .await?;

        check_token(token, "before DOM.focus in type_into_element")?;
        self.transport
            .send_command(
                session_id,
                "DOM.focus",
                json!({ "backendNodeId": revalidated.backend_node_id }),
                Some(token),
                self.op_timeout,
            )
            .await
            .map_err(|err| map_dom_interaction_error(&revalidated, err))?;

        check_token(token, "before Input.insertText in type_into_element")?;
        self.transport
            .send_command(
                session_id,
                "Input.insertText",
                json!({ "text": sanitized }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        let post_target = self
            .verify_target_state(session_id, expected_target, token)
            .await?;

        let label = revalidated.redacted_label();
        let detail = if revalidated.is_password {
            info!(
                target_id = %post_target.target_id,
                element = %label,
                "typed redacted text into password field via CDP Input.insertText"
            );
            format!("Typed redacted input into {label}")
        } else {
            let preview = redact_sensitive_text(&sanitized, 64);
            info!(
                target_id = %post_target.target_id,
                element = %label,
                char_count = sanitized.chars().count(),
                "typed sanitized text into browser element via CDP Input.insertText"
            );
            format!("Typed '{preview}' into '{label}'")
        };

        Ok(BrowserOperationResult {
            operation: "type_into_element".to_string(),
            tab: Some(tab_from_identity(&post_target, true)),
            matched_element: Some(revalidated),
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail,
        })
    }

    /// Resolves, revalidates, scrolls into view, computes center coordinates, and clicks via `Input.dispatchMouseEvent`.
    pub async fn click_element(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let (live_target, revalidated) = self
            .prepare_verified_element(session_id, expected_target, hint, token)
            .await?;

        self.scroll_into_view_best_effort(session_id, &revalidated, token)
            .await?;

        let (x, y) = self
            .compute_element_center(session_id, &revalidated, token)
            .await?;

        for mouse_params in [
            json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
                "button": "none",
                "clickCount": 0,
            }),
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        ] {
            check_token(token, "before Input.dispatchMouseEvent in click_element")?;
            self.transport
                .send_command(
                    session_id,
                    "Input.dispatchMouseEvent",
                    mouse_params,
                    Some(token),
                    self.op_timeout,
                )
                .await?;
        }

        let label = revalidated.redacted_label();
        info!(
            target_id = %live_target.target_id,
            element = %label,
            x,
            y,
            "clicked browser element via CDP Input.dispatchMouseEvent"
        );

        Ok(BrowserOperationResult {
            operation: "click_element".to_string(),
            tab: Some(tab_from_identity(&live_target, true)),
            matched_element: Some(revalidated),
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("Clicked '{label}' at ({x:.1}, {y:.1})"),
        })
    }

    /// Focuses a verified button element via `DOM.focus` and dispatches `Enter` so HTML/React
    /// submit buttons trigger natively even when `Input.dispatchMouseEvent` compositor acks stall.
    pub async fn activate_element_via_focus_enter(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let (live_target, revalidated) = self
            .prepare_verified_element(session_id, expected_target, hint, token)
            .await?;

        self.focus_dom_backend_node(
            session_id,
            &revalidated,
            "in activate_element_via_focus_enter",
            token,
        )
        .await?;
        let key_res = self
            .press_key(session_id, &live_target, "Enter", token)
            .await?;

        let label = revalidated.redacted_label();
        info!(
            target_id = %live_target.target_id,
            element = %label,
            "activated browser button via CDP DOM.focus + Enter"
        );

        Ok(BrowserOperationResult {
            operation: "activate_element_enter".to_string(),
            tab: key_res.tab,
            matched_element: Some(revalidated),
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("Activated '{label}' via focus + Enter"),
        })
    }

    async fn focus_dom_backend_node(
        &self,
        session_id: Option<&str>,
        element: &BrowserElement,
        phase: &str,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        check_token(token, &format!("before DOM.focus {phase}"))?;
        self.transport
            .send_command(
                session_id,
                "DOM.focus",
                json!({ "backendNodeId": element.backend_node_id }),
                Some(token),
                self.op_timeout,
            )
            .await
            .map_err(|err| map_dom_interaction_error(element, err))?;
        Ok(())
    }

    /// Verifies live target identity and dispatches an explicit keyboard event (`rawKeyDown`/`keyDown` + `keyUp`).
    pub async fn press_key(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        key: &str,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let live_target = self
            .verify_target_state(session_id, expected_target, token)
            .await?;

        let spec = resolve_key_spec(key)?;

        let mut down_params = json!({
            "type": spec.down_type,
            "key": spec.key,
            "windowsVirtualKeyCode": spec.vk_code,
            "nativeVirtualKeyCode": spec.vk_code,
        });
        if !spec.code.is_empty() {
            down_params["code"] = json!(spec.code);
        }
        if let Some(ref text) = spec.text {
            down_params["text"] = json!(text);
            down_params["unmodifiedText"] = json!(text);
        }

        check_token(token, "before keyDown in press_key")?;
        self.transport
            .send_command(
                session_id,
                "Input.dispatchKeyEvent",
                down_params,
                Some(token),
                self.op_timeout,
            )
            .await?;

        let mut up_params = json!({
            "type": "keyUp",
            "key": spec.key,
            "windowsVirtualKeyCode": spec.vk_code,
            "nativeVirtualKeyCode": spec.vk_code,
        });
        if !spec.code.is_empty() {
            up_params["code"] = json!(spec.code);
        }

        check_token(token, "before keyUp in press_key")?;
        self.transport
            .send_command(
                session_id,
                "Input.dispatchKeyEvent",
                up_params,
                Some(token),
                self.op_timeout,
            )
            .await?;

        info!(
            target_id = %live_target.target_id,
            key = %spec.key,
            "dispatched explicit CDP Input.dispatchKeyEvent"
        );

        Ok(BrowserOperationResult {
            operation: "press_key".to_string(),
            tab: Some(tab_from_identity(&live_target, true)),
            matched_element: None,
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("Pressed key '{}'", spec.key),
        })
    }

    /// Verifies live target identity and dispatches a `mouseWheel` scroll event via `Input.dispatchMouseEvent`.
    pub async fn scroll_page(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        delta_x: i32,
        delta_y: i32,
        token: &TaskToken,
    ) -> Result<BrowserOperationResult, BrowserError> {
        let started = Instant::now();
        let live_target = self
            .verify_target_state(session_id, expected_target, token)
            .await?;

        check_token(
            token,
            "before Input.dispatchMouseEvent(mouseWheel) in scroll_page",
        )?;
        self.transport
            .send_command(
                session_id,
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseWheel",
                    "x": 100,
                    "y": 100,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                }),
                Some(token),
                self.op_timeout,
            )
            .await?;

        info!(
            target_id = %live_target.target_id,
            delta_x,
            delta_y,
            "scrolled browser page via CDP Input.dispatchMouseEvent(mouseWheel)"
        );

        Ok(BrowserOperationResult {
            operation: "scroll_page".to_string(),
            tab: Some(tab_from_identity(&live_target, true)),
            matched_element: None,
            page_text: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            verified: true,
            detail: format!("Scrolled page by ({delta_x}, {delta_y})"),
        })
    }

    async fn prepare_verified_element(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        hint: &BrowserElementHint,
        token: &TaskToken,
    ) -> Result<(BrowserTargetIdentity, BrowserElement), BrowserError> {
        let live_target = self
            .verify_target_state(session_id, expected_target, token)
            .await?;

        let resolved = self
            .discovery
            .resolve_element(session_id, hint, &live_target, Some(token), self.op_timeout)
            .await?;

        let revalidated = self
            .discovery
            .revalidate_element(
                session_id,
                &resolved,
                &live_target,
                Some(token),
                self.op_timeout,
            )
            .await?;

        if revalidated.is_password && !hint.allow_password_fields {
            return Err(BrowserError::ElementNotInteractable {
                element: revalidated.redacted_label(),
                reason:
                    "password field interaction is blocked unless allow_password_fields is enabled"
                        .to_string(),
            });
        }

        if !revalidated.visible || !revalidated.enabled {
            return Err(BrowserError::ElementNotInteractable {
                element: revalidated.redacted_label(),
                reason: "element is hidden or disabled".to_string(),
            });
        }

        Ok((live_target, revalidated))
    }

    async fn verify_target_state(
        &self,
        session_id: Option<&str>,
        expected_target: &BrowserTargetIdentity,
        token: &TaskToken,
    ) -> Result<BrowserTargetIdentity, BrowserError> {
        check_token(token, "before verifying target identity")?;

        if let (Some(call_sid), Some(exp_sid)) = (session_id, expected_target.session_id.as_deref())
            && call_sid != exp_sid
        {
            return Err(BrowserError::TabMismatch {
                expected_tab: expected_target.target_id.clone(),
                actual_tab: call_sid.to_string(),
            });
        }

        if let Some(sid) = session_id {
            match self
                .transport
                .send_command(
                    Some(sid),
                    "Target.getTargetInfo",
                    json!({}),
                    Some(token),
                    self.op_timeout,
                )
                .await
            {
                Ok(val) => {
                    if let Some(info) = val.get("targetInfo").filter(|v| v.is_object())
                        && let Some(actual_id) = info.get("targetId").and_then(Value::as_str)
                        && !actual_id.trim().is_empty()
                    {
                        let actual_url = info
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or(&expected_target.url)
                            .to_string();
                        let actual_origin = extract_origin(&actual_url);
                        let actual_title = info
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or(&expected_target.title)
                            .to_string();
                        let actual_identity = BrowserTargetIdentity {
                            target_id: actual_id.to_string(),
                            session_id: Some(sid.to_string()),
                            origin: if actual_origin.is_empty() {
                                expected_target.origin.clone()
                            } else {
                                actual_origin
                            },
                            url: actual_url,
                            title: actual_title,
                        };
                        self.targets
                            .verify_target_identity(expected_target, &actual_identity)?;
                    }
                }
                Err(err @ BrowserError::Cancelled(_))
                | Err(err @ BrowserError::Disconnected(_)) => return Err(err),
                Err(BrowserError::ProtocolError { message, .. }) => {
                    let lower = message.to_ascii_lowercase();
                    if lower.contains("no target")
                        || lower.contains("closed")
                        || lower.contains("detached")
                    {
                        return Err(BrowserError::TargetClosed(
                            expected_target.target_id.clone(),
                        ));
                    }
                    debug!(%message, "Target.getTargetInfo unavailable; relying on Target.getTargets");
                }
                Err(err) => return Err(err),
            }
        }

        self.targets
            .verify_target_live(expected_target, Some(token), self.op_timeout)
            .await
    }

    async fn scroll_into_view_best_effort(
        &self,
        session_id: Option<&str>,
        element: &BrowserElement,
        token: &TaskToken,
    ) -> Result<(), BrowserError> {
        check_token(token, "before DOM.scrollIntoViewIfNeeded")?;
        match self
            .transport
            .send_command(
                session_id,
                "DOM.scrollIntoViewIfNeeded",
                json!({ "backendNodeId": element.backend_node_id }),
                Some(token),
                self.op_timeout,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(err @ BrowserError::Cancelled(_)) | Err(err @ BrowserError::Disconnected(_)) => {
                Err(err)
            }
            Err(BrowserError::ProtocolError { message, .. }) => {
                if is_detached_message(&message) {
                    return Err(BrowserError::StaleElement {
                        element_id: element.element_id.clone(),
                        reason: format!(
                            "DOM.scrollIntoViewIfNeeded reported detached node: {message}"
                        ),
                    });
                }
                debug!(
                    element_id = %element.element_id,
                    %message,
                    "DOM.scrollIntoViewIfNeeded best-effort step ignored protocol error"
                );
                Ok(())
            }
            Err(err) => {
                debug!(
                    element_id = %element.element_id,
                    error = %err,
                    "DOM.scrollIntoViewIfNeeded best-effort step failed"
                );
                Ok(())
            }
        }
    }

    async fn compute_element_center(
        &self,
        session_id: Option<&str>,
        element: &BrowserElement,
        token: &TaskToken,
    ) -> Result<(f64, f64), BrowserError> {
        check_token(token, "before DOM.getContentQuads in click_element")?;
        match self
            .transport
            .send_command(
                session_id,
                "DOM.getContentQuads",
                json!({ "backendNodeId": element.backend_node_id }),
                Some(token),
                self.op_timeout,
            )
            .await
        {
            Ok(val) => {
                if let Some(quads) = val.get("quads").and_then(Value::as_array) {
                    for quad in quads {
                        if let Some(center) = quad_array_center(quad) {
                            return Ok(center);
                        }
                    }
                    return Err(BrowserError::ElementNotInteractable {
                        element: element.redacted_label(),
                        reason: "element content quads have zero or invalid area".to_string(),
                    });
                }
            }
            Err(err @ BrowserError::Cancelled(_)) | Err(err @ BrowserError::Disconnected(_)) => {
                return Err(err);
            }
            Err(BrowserError::ProtocolError { message, .. }) => {
                if is_detached_message(&message) {
                    return Err(BrowserError::StaleElement {
                        element_id: element.element_id.clone(),
                        reason: format!("DOM.getContentQuads reported detached node: {message}"),
                    });
                }
                debug!(
                    element_id = %element.element_id,
                    %message,
                    "DOM.getContentQuads unavailable; falling back to DOM.getBoxModel / rect"
                );
            }
            Err(err) => return Err(err),
        }

        check_token(token, "before DOM.getBoxModel in click_element")?;
        match self
            .transport
            .send_command(
                session_id,
                "DOM.getBoxModel",
                json!({ "backendNodeId": element.backend_node_id }),
                Some(token),
                self.op_timeout,
            )
            .await
        {
            Ok(val) => {
                if let Some(model) = val.get("model").filter(|v| v.is_object()) {
                    if let Some(center) = box_model_center(model) {
                        return Ok(center);
                    }
                    return Err(BrowserError::ElementNotInteractable {
                        element: element.redacted_label(),
                        reason: "element box model has zero or invalid bounding box".to_string(),
                    });
                }
            }
            Err(err @ BrowserError::Cancelled(_)) | Err(err @ BrowserError::Disconnected(_)) => {
                return Err(err);
            }
            Err(BrowserError::ProtocolError { message, .. }) => {
                if is_detached_message(&message) {
                    return Err(BrowserError::StaleElement {
                        element_id: element.element_id.clone(),
                        reason: format!("DOM.getBoxModel reported detached node: {message}"),
                    });
                }
                return Err(BrowserError::ElementNotInteractable {
                    element: element.redacted_label(),
                    reason: format!("element is not clickable ({message})"),
                });
            }
            Err(err) => return Err(err),
        }

        if let Some((x, y, w, h)) = element.rect
            && w > 0.0
            && h > 0.0
            && x.is_finite()
            && y.is_finite()
            && w.is_finite()
            && h.is_finite()
        {
            return Ok((x + w / 2.0, y + h / 2.0));
        }

        Err(BrowserError::ElementNotInteractable {
            element: element.redacted_label(),
            reason: "element has no valid positive bounding box".to_string(),
        })
    }
}

/// Sanitizes CR/LF/line-separator characters (`\r`, `\n`, `\u{2028}`, `\u{2029}`, `\u{0085}`)
/// into spaces and strips all remaining control characters so typing never implicitly triggers submission.
pub fn sanitize_text_for_typing(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\u{2028}' | '\u{2029}' | '\u{0085}' => {
                out.push(' ');
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone)]
struct KeySpec {
    down_type: &'static str,
    key: String,
    code: String,
    vk_code: i64,
    text: Option<String>,
}

fn resolve_key_spec(raw: &str) -> Result<KeySpec, BrowserError> {
    let trimmed = raw.trim();
    if raw == " " || trimmed.eq_ignore_ascii_case("space") {
        return Ok(KeySpec {
            down_type: "keyDown",
            key: " ".to_string(),
            code: "Space".to_string(),
            vk_code: 32,
            text: Some(" ".to_string()),
        });
    }
    if trimmed.is_empty() {
        return Err(BrowserError::ElementNotInteractable {
            element: raw.to_string(),
            reason: "key must not be empty".to_string(),
        });
    }

    match trimmed.to_ascii_lowercase().as_str() {
        "enter" | "return" => Ok(KeySpec {
            down_type: "keyDown",
            key: "Enter".to_string(),
            code: "Enter".to_string(),
            vk_code: 13,
            text: Some("\r".to_string()),
        }),
        "tab" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "Tab".to_string(),
            code: "Tab".to_string(),
            vk_code: 9,
            text: None,
        }),
        "escape" | "esc" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "Escape".to_string(),
            code: "Escape".to_string(),
            vk_code: 27,
            text: None,
        }),
        "backspace" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "Backspace".to_string(),
            code: "Backspace".to_string(),
            vk_code: 8,
            text: None,
        }),
        "delete" | "del" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "Delete".to_string(),
            code: "Delete".to_string(),
            vk_code: 46,
            text: None,
        }),
        "arrowup" | "up" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "ArrowUp".to_string(),
            code: "ArrowUp".to_string(),
            vk_code: 38,
            text: None,
        }),
        "arrowdown" | "down" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "ArrowDown".to_string(),
            code: "ArrowDown".to_string(),
            vk_code: 40,
            text: None,
        }),
        "arrowleft" | "left" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "ArrowLeft".to_string(),
            code: "ArrowLeft".to_string(),
            vk_code: 37,
            text: None,
        }),
        "arrowright" | "right" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "ArrowRight".to_string(),
            code: "ArrowRight".to_string(),
            vk_code: 39,
            text: None,
        }),
        "home" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "Home".to_string(),
            code: "Home".to_string(),
            vk_code: 36,
            text: None,
        }),
        "end" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "End".to_string(),
            code: "End".to_string(),
            vk_code: 35,
            text: None,
        }),
        "pageup" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "PageUp".to_string(),
            code: "PageUp".to_string(),
            vk_code: 33,
            text: None,
        }),
        "pagedown" => Ok(KeySpec {
            down_type: "rawKeyDown",
            key: "PageDown".to_string(),
            code: "PageDown".to_string(),
            vk_code: 34,
            text: None,
        }),
        _ => {
            let mut chars = trimmed.chars();
            if let (Some(ch), None) = (chars.next(), chars.next())
                && !ch.is_control()
            {
                let code = if ch.is_ascii_alphabetic() {
                    format!("Key{}", ch.to_ascii_uppercase())
                } else if ch.is_ascii_digit() {
                    format!("Digit{ch}")
                } else {
                    String::new()
                };
                let vk_code = if ch.is_ascii() {
                    i64::from(ch.to_ascii_uppercase() as u8)
                } else {
                    0
                };
                let s = ch.to_string();
                return Ok(KeySpec {
                    down_type: "keyDown",
                    key: s.clone(),
                    code,
                    vk_code,
                    text: Some(s),
                });
            }

            Err(BrowserError::ElementNotInteractable {
                element: raw.to_string(),
                reason: format!("unsupported key '{raw}'"),
            })
        }
    }
}

fn check_token(token: &TaskToken, context: &str) -> Result<(), BrowserError> {
    if token.is_stale() {
        return Err(BrowserError::Cancelled(format!(
            "stale task token {context}"
        )));
    }
    Ok(())
}

fn tab_from_identity(identity: &BrowserTargetIdentity, active: bool) -> BrowserTab {
    BrowserTab {
        tab_id: identity.target_id.clone(),
        session_id: identity.session_id.clone(),
        title: identity.title.clone(),
        url: identity.url.clone(),
        origin: identity.origin.clone(),
        active,
        incognito: false,
    }
}

fn is_detached_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no node")
        || lower.contains("could not find node")
        || lower.contains("not found")
        || lower.contains("detached")
}

fn map_dom_interaction_error(element: &BrowserElement, err: BrowserError) -> BrowserError {
    if let BrowserError::ProtocolError { message, .. } = &err {
        if is_detached_message(message) {
            return BrowserError::StaleElement {
                element_id: element.element_id.clone(),
                reason: message.clone(),
            };
        }
        if message.to_ascii_lowercase().contains("not focusable") {
            return BrowserError::ElementNotInteractable {
                element: element.redacted_label(),
                reason: message.clone(),
            };
        }
    }
    err
}

fn quad_array_center(quad: &Value) -> Option<(f64, f64)> {
    let arr = quad.as_array()?;
    if arr.len() < 8 {
        return None;
    }
    let xs = [
        arr[0].as_f64()?,
        arr[2].as_f64()?,
        arr[4].as_f64()?,
        arr[6].as_f64()?,
    ];
    let ys = [
        arr[1].as_f64()?,
        arr[3].as_f64()?,
        arr[5].as_f64()?,
        arr[7].as_f64()?,
    ];
    if xs.iter().chain(ys.iter()).any(|v| !v.is_finite()) {
        return None;
    }
    let min_x = xs.into_iter().fold(f64::INFINITY, f64::min);
    let max_x = xs.into_iter().fold(f64::NEG_INFINITY, f64::max);
    let min_y = ys.into_iter().fold(f64::INFINITY, f64::min);
    let max_y = ys.into_iter().fold(f64::NEG_INFINITY, f64::max);
    if max_x - min_x <= 0.0 || max_y - min_y <= 0.0 {
        return None;
    }
    Some(((min_x + max_x) / 2.0, (min_y + max_y) / 2.0))
}

fn box_model_center(model: &Value) -> Option<(f64, f64)> {
    for key in ["content", "border", "padding"] {
        if let Some(quad) = model.get(key)
            && let Some(center) = quad_array_center(quad)
        {
            return Some(center);
        }
    }
    let width = model.get("width").and_then(Value::as_f64)?;
    let height = model.get("height").and_then(Value::as_f64)?;
    if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
        return Some((width / 2.0, height / 2.0));
    }
    None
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

    fn install_standard_page_mock(mock: &MockCdpTransport, target: &BrowserTargetIdentity) {
        let target_id = target.target_id.clone();
        let target_url = target.url.clone();
        let target_title = target.title.clone();
        mock.set_handler(move |_sid, method, params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": target_id,
                    "type": "page",
                    "title": target_title,
                    "url": target_url,
                    "attached": true
                }]
            })),
            "Target.getTargetInfo" => Ok(json!({
                "targetInfo": {
                    "targetId": target_id,
                    "type": "page",
                    "title": target_title,
                    "url": target_url,
                    "attached": true
                }
            })),
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [
                    {
                        "nodeId": "1",
                        "role": { "value": "textbox" },
                        "name": { "value": "Search" },
                        "backendDOMNodeId": 10,
                        "properties": [
                            { "name": "editable", "value": { "value": "plaintext" } }
                        ]
                    },
                    {
                        "nodeId": "2",
                        "role": { "value": "button" },
                        "name": { "value": "Continue" },
                        "backendDOMNodeId": 20
                    }
                ]
            })),
            "DOM.getDocument" => Ok(json!({
                "root": {
                    "backendNodeId": 1,
                    "documentURL": target_url,
                    "frameId": "main",
                    "children": [
                        {
                            "backendNodeId": 10,
                            "localName": "input",
                            "attributes": ["type", "text", "aria-label", "Search"]
                        },
                        {
                            "backendNodeId": 20,
                            "localName": "button",
                            "attributes": ["type", "button"]
                        }
                    ]
                }
            })),
            "DOM.describeNode" => {
                let id = params
                    .get("backendNodeId")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if id == 10 {
                    Ok(json!({
                        "node": {
                            "backendNodeId": 10,
                            "localName": "input",
                            "attributes": ["type", "text", "aria-label", "Search"]
                        }
                    }))
                } else {
                    Ok(json!({
                        "node": {
                            "backendNodeId": 20,
                            "localName": "button",
                            "attributes": ["type", "button"]
                        }
                    }))
                }
            }
            "DOM.getBoxModel" => Ok(json!({
                "model": {
                    "content": [100.0, 200.0, 220.0, 200.0, 220.0, 240.0, 100.0, 240.0],
                    "width": 120.0,
                    "height": 40.0
                }
            })),
            "DOM.getContentQuads" => Ok(json!({
                "quads": [[100.0, 200.0, 220.0, 200.0, 220.0, 240.0, 100.0, 240.0]]
            })),
            _ => Ok(json!({})),
        });
    }

    #[test]
    fn sanitize_text_for_typing_strips_newlines_and_control_chars() {
        let raw = "hello\nworld\r\nfoo\u{2028}bar\u{2029}baz\u{0085}qux\x00\t\x1b!";
        let sanitized = sanitize_text_for_typing(raw);
        assert_eq!(sanitized, "hello world foo bar baz qux!");
        assert!(!sanitized.chars().any(char::is_control));
    }

    #[tokio::test]
    async fn focus_type_click_press_key_and_scroll_dispatch_safe_cdp_only() {
        let mock = Arc::new(MockCdpTransport::new());
        let target = sample_target();
        install_standard_page_mock(&mock, &target);

        let interactor = BrowserInteractor::new(mock.clone(), Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let focus_res = interactor
            .focus_element(
                Some("sess-1"),
                &target,
                &BrowserElementHint::for_query("Search"),
                &token,
            )
            .await
            .unwrap();
        assert!(focus_res.verified);
        assert_eq!(focus_res.operation, "focus_element");

        let type_res = interactor
            .type_into_element(
                Some("sess-1"),
                &target,
                &BrowserElementHint::for_query("Search"),
                "rust\ncargo\x07",
                &token,
            )
            .await
            .unwrap();
        assert!(type_res.verified);
        assert!(type_res.detail.contains("rust cargo"));

        let click_res = interactor
            .click_element(
                Some("sess-1"),
                &target,
                &BrowserElementHint::for_query("Continue"),
                &token,
            )
            .await
            .unwrap();
        assert!(click_res.verified);
        assert!(click_res.detail.contains("160.0, 220.0"));

        let key_res = interactor
            .press_key(Some("sess-1"), &target, "Enter", &token)
            .await
            .unwrap();
        assert!(key_res.verified);

        let scroll_res = interactor
            .scroll_page(Some("sess-1"), &target, 0, 320, &token)
            .await
            .unwrap();
        assert!(scroll_res.verified);

        let cmds = mock.take_commands();
        for blocked in [
            "Runtime.evaluate",
            "Runtime.callFunctionOn",
            "Runtime.compileScript",
            "Page.addScriptToEvaluateOnNewDocument",
        ] {
            assert!(!cmds.iter().any(|(_, m, _)| m == blocked));
        }

        let insert_cmd = cmds
            .iter()
            .find(|(_, m, _)| m == "Input.insertText")
            .expect("Input.insertText must be dispatched");
        assert_eq!(insert_cmd.2["text"], "rust cargo");

        let mouse_cmds: Vec<_> = cmds
            .iter()
            .filter(|(_, m, _)| m == "Input.dispatchMouseEvent")
            .collect();
        assert_eq!(mouse_cmds.len(), 4);
        assert_eq!(mouse_cmds[0].2["type"], "mouseMoved");
        assert_eq!(mouse_cmds[1].2["type"], "mousePressed");
        assert_eq!(mouse_cmds[1].2["x"], 160.0);
        assert_eq!(mouse_cmds[1].2["y"], 220.0);
        assert_eq!(mouse_cmds[2].2["type"], "mouseReleased");
        assert_eq!(mouse_cmds[3].2["type"], "mouseWheel");
        assert_eq!(mouse_cmds[3].2["deltaY"], 320);

        let key_cmds: Vec<_> = cmds
            .iter()
            .filter(|(_, m, _)| m == "Input.dispatchKeyEvent")
            .collect();
        assert_eq!(key_cmds.len(), 2);
        assert_eq!(key_cmds[0].2["type"], "keyDown");
        assert_eq!(key_cmds[0].2["key"], "Enter");
        assert_eq!(key_cmds[1].2["type"], "keyUp");
        assert_eq!(key_cmds[1].2["key"], "Enter");
    }

    #[tokio::test]
    async fn click_element_fails_cleanly_when_bounding_box_is_missing_or_zero() {
        let mock = Arc::new(MockCdpTransport::new());
        let target = sample_target();
        mock.set_handler(move |_sid, method, _params| match method {
            "Target.getTargets" => Ok(json!({
                "targetInfos": [{
                    "targetId": "tab-1",
                    "type": "page",
                    "title": "Example Form",
                    "url": "https://example.com/form",
                    "attached": true
                }]
            })),
            "Accessibility.getFullAXTree" => Ok(json!({
                "nodes": [{
                    "nodeId": "1",
                    "role": { "value": "button" },
                    "name": { "value": "ZeroButton" },
                    "backendDOMNodeId": 30
                }]
            })),
            "DOM.getDocument" => Ok(json!({
                "root": {
                    "backendNodeId": 1,
                    "documentURL": "https://example.com/form",
                    "frameId": "main",
                    "children": [{
                        "backendNodeId": 30,
                        "localName": "button",
                        "attributes": []
                    }]
                }
            })),
            "DOM.describeNode" => Ok(json!({
                "node": {
                    "backendNodeId": 30,
                    "localName": "button",
                    "attributes": []
                }
            })),
            "DOM.getBoxModel" => Ok(json!({
                "model": {
                    "content": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                    "width": 0.0,
                    "height": 0.0
                }
            })),
            _ => Ok(json!({})),
        });

        let interactor = BrowserInteractor::new(mock, Duration::from_secs(2));
        let cancel = CancellationController::new();
        let token = cancel.begin_task(None);

        let err = interactor
            .click_element(
                Some("sess-1"),
                &target,
                &BrowserElementHint::for_query("ZeroButton"),
                &token,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BrowserError::ElementNotInteractable { .. }));
    }
}
