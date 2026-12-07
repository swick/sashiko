// Copyright 2026 The Sashiko Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The EnMaaS provider: an OpenAI-compatible gateway whose bearer keys are
//! issued, and expired, by a management API.
//!
//! EnMaaS (Enterprise Models-as-a-Service) proxies model endpoints behind a
//! gateway; clients hold EnMaaS keys rather than upstream provider
//! credentials, and those keys expire. This provider reuses the
//! chat-completions transport against the gateway and owns only the
//! credential lifecycle: it issues a key through the management API, sends
//! it as the gateway bearer, and rotates it before it expires or after an
//! authentication failure, so a long-running daemon never depends on a
//! manually rotated key. A static key from the environment skips the
//! management API entirely.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::ai::claude::{ClaudeClient, ClaudeError};
use crate::ai::openai::{OpenAiCompatClient, OpenAiProviderType};
use crate::ai::openai_common::OpenAiCompatError;
use crate::ai::{
    AiErrorClass, AiProvider, AiRequest, AiResponse, ClassifyAiError, DEFAULT_RETRY_AFTER,
    ProviderCapabilities,
};
use crate::settings::{AiSettings, EnmaasSettings};
use crate::utils::redact_secret;

/// The management API bearer, from the deployment's management secret.
pub const MANAGEMENT_TOKEN_ENV: &str = "ENMAAS_MANAGEMENT_TOKEN";

/// A static gateway key, for deployments that rotate keys outside Sashiko.
pub const STATIC_KEY_ENV: &str = "ENMAAS_API_KEY";

/// A key is replaced when less than this remains of its lifetime, so a
/// request never starts on a key that dies while the model works.
const REFRESH_MARGIN_SECS: i64 = 5 * 60;

/// A key-issuance failure, classified so the retry stack can tell a
/// momentary management-API blip from a permanent configuration problem.
/// Without this type, issuance errors reach the classifier as untyped
/// anyhow errors and fall back to Fatal, so a transient 429 or 503 at a
/// rotation moment fails the review with no retry at any layer.
#[derive(Debug, thiserror::Error)]
pub enum EnmaasError {
    /// The management API asked for patience (HTTP 429).
    #[error("EnMaaS key issuance rate limited: {0}")]
    RateLimited(String),
    /// The management API or the network to it failed in a way another
    /// attempt may not meet: a transport failure or an HTTP 5xx.
    #[error("EnMaaS key issuance transient failure: {0}")]
    Transient(String),
    /// The management API refused the request in a way a retry cannot
    /// fix: an HTTP 4xx other than 429, or an unusable response body.
    #[error("EnMaaS key issuance failed: {0}")]
    Fatal(String),
}

impl ClassifyAiError for EnmaasError {
    fn ai_error_class(&self) -> AiErrorClass {
        match self {
            EnmaasError::RateLimited(_) => AiErrorClass::RateLimit {
                retry_after: DEFAULT_RETRY_AFTER,
            },
            EnmaasError::Transient(_) => AiErrorClass::Transient {
                retry_after: DEFAULT_RETRY_AFTER,
            },
            EnmaasError::Fatal(_) => AiErrorClass::Fatal,
        }
    }
}

/// How the provider obtains the bearer the gateway authenticates.
enum KeySource {
    /// A fixed key from the environment. It never expires and never
    /// rotates; an authentication failure is a configuration problem a
    /// rotation cannot fix.
    Static(String),
    /// Keys issued by the management API.
    Managed {
        /// The POST endpoint for key issuance.
        endpoint: String,
        /// Name for issued keys. Required for regular keys, optional for
        /// ephemeral ones.
        name: Option<String>,
        /// Whether to request one-hour ephemeral keys.
        ephemeral: bool,
        /// Expiration to request (e.g. "1h"); None keeps the service
        /// default.
        expires_in: Option<String>,
    },
}

/// Which wire protocol the gateway is spoken to with.
#[derive(Clone, Copy)]
enum Transport {
    /// OpenAI chat completions at {gateway}/v1/chat/completions: the
    /// compatibility baseline any EnMaaS gateway serves.
    Chat,
    /// Anthropic messages at {gateway}/v1/messages, with client-managed
    /// prompt-caching breakpoints, which make the re-sent conversation
    /// prefix cheap on gateways that honor them.
    Anthropic,
}

/// A gateway key and when it stops working.
#[derive(Clone)]
struct IssuedKey {
    value: String,
    /// The management API's id for this key, used to revoke a superseded
    /// regular key; absent for static keys and for responses that name
    /// none.
    id: Option<String>,
    expires_at: Option<DateTime<Utc>>,
}

impl IssuedKey {
    /// Whether the key should be replaced before the next request. An
    /// empty value is the placeholder held before the first issuance.
    fn needs_refresh(&self) -> bool {
        if self.value.is_empty() {
            return true;
        }
        self.expires_at.is_some_and(|expires| {
            Utc::now().timestamp() + REFRESH_MARGIN_SECS >= expires.timestamp()
        })
    }
}

/// The inner client and the key it carries. Rebuilt wholesale on rotation,
/// because the key rides as a per-request header (or the claude client's
/// api key) frozen into the client at construction. The generation counts
/// rotations, so a request rejected by one key can tell whether the
/// current key is one it has already tried.
struct ProviderState {
    key: IssuedKey,
    inner: Arc<dyn AiProvider>,
    generation: u64,
}

pub struct EnmaasProvider {
    model: String,
    context_window_size: usize,
    max_tokens: u32,
    effort: Option<String>,
    stream: bool,
    api_timeout_secs: u64,
    gateway_url: String,
    transport: Transport,
    key_source: KeySource,
    management_token: Option<String>,
    management_client: reqwest::Client,
    /// Serializes key issuance. A herd of concurrent requests that sees
    /// the same stale or rejected key must mint one replacement, not one
    /// each; the lock is held across the issuance call and dropped before
    /// any transport request runs.
    issuance_lock: tokio::sync::Mutex<()>,
    state: RwLock<ProviderState>,
}

impl EnmaasProvider {
    pub fn new(ai: &AiSettings, settings: &EnmaasSettings) -> Result<Self> {
        let api = settings
            .api
            .as_deref()
            .map(str::trim)
            .map(str::to_lowercase)
            .unwrap_or_default();
        let transport = match api.as_str() {
            "" | "chat" => Transport::Chat,
            "anthropic" => Transport::Anthropic,
            other => anyhow::bail!(
                "unsupported enmaas api {other:?}: expected \"chat\" or \"anthropic\""
            ),
        };
        let context_window_size = settings
            .context_window_size
            .unwrap_or_else(|| OpenAiCompatClient::default_context_window_for_model(&ai.model));
        let max_tokens = settings.max_tokens.unwrap_or(match transport {
            Transport::Chat => 4096,
            Transport::Anthropic => crate::settings::default_claude_max_tokens(),
        });

        let management_token = env_non_empty(MANAGEMENT_TOKEN_ENV);
        let static_key = env_non_empty(STATIC_KEY_ENV);
        let endpoint = settings.keys_endpoint.clone().or_else(|| {
            settings
                .management_base_url
                .as_ref()
                .map(|base| format!("{}/v1/api-keys", base.trim_end_matches('/')))
        });
        let key_source = if management_token.is_some() {
            let Some(endpoint) = endpoint else {
                anyhow::bail!(
                    "provider enmaas needs either keys_endpoint or management_base_url \
                     when {MANAGEMENT_TOKEN_ENV} is set"
                );
            };
            if !settings.ephemeral && settings.key_name.is_none() {
                anyhow::bail!(
                    "regular (non-ephemeral) EnMaaS keys require key_name; \
                     set key_name or ephemeral = true"
                );
            }
            KeySource::Managed {
                endpoint,
                name: settings.key_name.clone(),
                ephemeral: settings.ephemeral,
                expires_in: settings.expires_in.clone(),
            }
        } else if let Some(key) = static_key {
            KeySource::Static(key)
        } else {
            // Neither credential is present. Building anyway and failing at
            // the first request is the contract the OpenAI-compatible
            // provider gives an instance with no key, and it is what lets
            // configuration validation and the example settings load
            // without environment secrets.
            KeySource::Managed {
                endpoint: endpoint.unwrap_or_default(),
                name: settings.key_name.clone(),
                ephemeral: settings.ephemeral,
                expires_in: settings.expires_in.clone(),
            }
        };

        Self::assemble(
            ai.model.clone(),
            context_window_size,
            max_tokens,
            ai.api_timeout_secs,
            settings.gateway_url.clone(),
            settings.effort.clone(),
            settings.stream,
            transport,
            key_source,
            management_token,
        )
    }

    /// The constructor with every environment input passed in, so the
    /// rotation behaviour is testable without mutating process state.
    #[allow(clippy::too_many_arguments)]
    fn assemble(
        model: String,
        context_window_size: usize,
        max_tokens: u32,
        api_timeout_secs: u64,
        gateway_url: String,
        effort: Option<String>,
        stream: bool,
        transport: Transport,
        key_source: KeySource,
        management_token: Option<String>,
    ) -> Result<Self> {
        if let KeySource::Managed {
            ref endpoint,
            ephemeral,
            ref name,
            ..
        } = key_source
        {
            // An empty endpoint only matters when a token will actually
            // drive issuance; without credentials the first request fails
            // on the missing token first.
            if management_token.is_some() && endpoint.trim().is_empty() {
                anyhow::bail!("provider enmaas has an empty key-issuance endpoint");
            }
            if !ephemeral && name.is_none() {
                anyhow::bail!(
                    "regular (non-ephemeral) EnMaaS keys require key_name; \
                     set key_name or ephemeral = true"
                );
            }
        }

        // A managed key is issued lazily on the first request; the
        // placeholder inner exists so capabilities and the cache identity
        // answer before any key exists.
        let (key, inner) = match &key_source {
            KeySource::Static(key) => (
                IssuedKey {
                    value: key.clone(),
                    id: None,
                    expires_at: None,
                },
                build_transport_inner(
                    transport,
                    &gateway_url,
                    &model,
                    context_window_size,
                    max_tokens,
                    api_timeout_secs,
                    effort.as_deref(),
                    stream,
                    Some(key),
                )?,
            ),
            KeySource::Managed { .. } => (
                IssuedKey {
                    value: String::new(),
                    id: None,
                    expires_at: None,
                },
                build_transport_inner(
                    transport,
                    &gateway_url,
                    &model,
                    context_window_size,
                    max_tokens,
                    api_timeout_secs,
                    effort.as_deref(),
                    stream,
                    None,
                )?,
            ),
        };

        Ok(Self {
            model,
            context_window_size,
            max_tokens,
            effort,
            stream,
            api_timeout_secs,
            gateway_url,
            transport,
            key_source,
            management_token,
            // Bounded like every other AI-path client: an issuance
            // endpoint that accepts the connection and then goes silent
            // would otherwise park generate_content, and with it a review
            // concurrency permit, for the process lifetime.
            management_client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(api_timeout_secs))
                .build()
                .context("failed to build the EnMaaS management client")?,
            state: RwLock::new(ProviderState {
                key,
                inner,
                generation: 0,
            }),
            issuance_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// The client for the current key. Cloned out of the lock so a request
    /// runs without holding it.
    fn current_inner(&self) -> Arc<dyn AiProvider> {
        self.state
            .read()
            .expect("the enmaas state lock is only held across memory operations")
            .inner
            .clone()
    }

    fn current_key_needs_refresh(&self) -> bool {
        self.state
            .read()
            .expect("the enmaas state lock is only held across memory operations")
            .key
            .needs_refresh()
    }

    /// Whether the key comes from the management API and can be replaced.
    fn key_source_is_managed(&self) -> bool {
        matches!(self.key_source, KeySource::Managed { .. })
    }

    /// Issues a key if none is held or the held one is near expiry.
    /// Issues a key if none is held or the held one is near expiry. The
    /// lock serializes the herd: every concurrent request that sees the
    /// same stale key waits here, and the re-check under the lock sends
    /// it on with the key the first waiter minted instead of minting its
    /// own.
    async fn ensure_fresh_key(&self) -> Result<()> {
        if !self.current_key_needs_refresh() {
            return Ok(());
        }
        let _guard = self.issuance_lock.lock().await;
        if !self.current_key_needs_refresh() {
            return Ok(());
        }
        self.rotate().await
    }

    /// Re-issues after the gateway rejected the key a request ran with.
    /// A rejection that arrived while another request had already
    /// re-issued means the current key is one this request has not tried,
    /// so it is used as-is; only the first rejection per generation pays
    /// for a new key.
    async fn rotate_after_rejection(&self, rejected_generation: u64) -> Result<()> {
        let _guard = self.issuance_lock.lock().await;
        if self.current_generation() != rejected_generation {
            return Ok(());
        }
        self.rotate().await
    }

    /// The rotation generation the current key belongs to.
    fn current_generation(&self) -> u64 {
        self.state
            .read()
            .expect("the enmaas state lock is only held across memory operations")
            .generation
    }

    /// Issues a new key and swaps the inner client onto it. Only called
    /// under the issuance lock. A superseded regular key is revoked
    /// best-effort after the swap — an ephemeral key expires on its own,
    /// and a revocation failure must not fail the rotation that already
    /// succeeded.
    async fn rotate(&self) -> Result<()> {
        let key = self.issue_key().await?;
        let inner = build_transport_inner(
            self.transport,
            &self.gateway_url,
            &self.model,
            self.context_window_size,
            self.max_tokens,
            self.api_timeout_secs,
            self.effort.as_deref(),
            self.stream,
            Some(&key.value),
        )?;
        let superseded = {
            let mut state = self
                .state
                .write()
                .expect("the enmaas state lock is only held across memory operations");
            let replacement = ProviderState {
                key,
                inner,
                generation: state.generation + 1,
            };
            std::mem::replace(&mut *state, replacement).key
        };
        if let Some(ref id) = superseded.id
            && let KeySource::Managed {
                ephemeral: false, ..
            } = self.key_source
        {
            self.revoke_key(id).await;
        }
        Ok(())
    }

    /// Revokes a superseded key, best-effort: the failure is logged and
    /// the rotation stands, because a lingering key costs quota while a
    /// failed rotation costs the review.
    async fn revoke_key(&self, id: &str) {
        let KeySource::Managed {
            ref endpoint,
            ephemeral: false,
            ..
        } = self.key_source
        else {
            return;
        };
        let Some(token) = self.management_token.as_deref() else {
            return;
        };
        let url = format!("{}/{id}", endpoint.trim_end_matches('/'));
        match self
            .management_client
            .delete(&url)
            .bearer_auth(token)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => tracing::warn!(
                "{}failed to revoke superseded EnMaaS key at {}: HTTP {}",
                crate::ai::get_log_prefix(),
                redact_secret(&url),
                response.status()
            ),
            Err(e) => tracing::warn!(
                "{}failed to revoke superseded EnMaaS key at {}: {}",
                crate::ai::get_log_prefix(),
                redact_secret(&url),
                redact_secret(&e.to_string())
            ),
        }
    }

    async fn issue_key(&self) -> Result<IssuedKey> {
        let KeySource::Managed {
            ref endpoint,
            ref name,
            ephemeral,
            ref expires_in,
        } = self.key_source
        else {
            // Static keys never need a refresh, and an authentication
            // failure with one is a configuration problem, so this path is
            // unreachable through generate_content.
            anyhow::bail!("a static EnMaaS key cannot be rotated");
        };
        let token = self.management_token.as_deref().ok_or_else(|| {
            EnmaasError::Fatal(format!(
                "the EnMaaS provider has no {MANAGEMENT_TOKEN_ENV} to issue keys with; \
                 set it, or {STATIC_KEY_ENV} for a static key"
            ))
        })?;
        if endpoint.trim().is_empty() {
            return Err(EnmaasError::Fatal(
                "provider enmaas has no keys_endpoint or management_base_url to issue keys from"
                    .to_string(),
            )
            .into());
        }

        let mut body = serde_json::json!({
            "ephemeral": ephemeral,
            "description": "Issued by the Sashiko review daemon",
        });
        if let Some(name) = name {
            body["name"] = Value::String(name.clone());
        }
        if let Some(expires_in) = expires_in {
            body["expiresIn"] = Value::String(expires_in.clone());
        }

        // The endpoint is operator-supplied and may carry credentials in
        // its URL, and the transport error names the URL verbatim, so both
        // pass through redaction before anything is logged.
        let response = self
            .management_client
            .post(endpoint)
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                EnmaasError::Transient(format!(
                    "failed to reach the EnMaaS key endpoint {}: {}",
                    redact_secret(endpoint),
                    redact_secret(&e.to_string())
                ))
            })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(classify_issuance_status(status, redact_secret(&text)).into());
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| EnmaasError::Fatal(format!("response is not JSON: {e}")))?;
        let value = parsed["key"]
            .as_str()
            .map(str::to_string)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| EnmaasError::Fatal("response contains no key".to_string()))?;
        let expires_at = match parsed["expiresAt"].as_str() {
            Some(stamp) => match DateTime::parse_from_rfc3339(stamp) {
                Ok(stamp) => Some(stamp.with_timezone(&Utc)),
                Err(e) => {
                    // An unparseable expiry silently disables proactive
                    // rotation — the key is treated as never-expiring and
                    // dies at the gateway mid-window — so the degradation
                    // must at least be visible.
                    tracing::warn!(
                        "EnMaaS key issuance returned an unparseable expiresAt \
                         {stamp:?} ({e}); treating the key as never-expiring, so \
                         rotation happens only after a gateway rejection"
                    );
                    None
                }
            },
            None => None,
        };
        let id = parsed["id"]
            .as_str()
            .map(str::to_string)
            .filter(|id| !id.is_empty());
        Ok(IssuedKey {
            value,
            id,
            expires_at,
        })
    }
}

/// Maps a failed key-issuance response onto the error class the retry
/// stack acts on: 429 asks for patience, 5xx may recover, anything else is
/// a configuration or request problem a retry cannot fix.
fn classify_issuance_status(status: reqwest::StatusCode, detail: String) -> EnmaasError {
    match status {
        reqwest::StatusCode::TOO_MANY_REQUESTS => EnmaasError::RateLimited(detail),
        status if status.is_server_error() => EnmaasError::Transient(detail),
        _ => EnmaasError::Fatal(detail),
    }
}

/// Reads an environment variable, treating whitespace-only as unset.
fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Builds the client that talks to the gateway, with the given key frozen
/// in. One function for construction and rotation so both paths build the
/// same client.
#[allow(clippy::too_many_arguments)]
fn build_transport_inner(
    transport: Transport,
    gateway_url: &str,
    model: &str,
    context_window_size: usize,
    max_tokens: u32,
    api_timeout_secs: u64,
    effort: Option<&str>,
    stream: bool,
    key: Option<&str>,
) -> Result<Arc<dyn AiProvider>> {
    match transport {
        Transport::Chat => {
            let mut client = OpenAiCompatClient::new(
                gateway_endpoint_base(gateway_url),
                OpenAiProviderType::OpenAiCompatible,
                model.to_string(),
                context_window_size,
                max_tokens,
                api_timeout_secs,
                effort.map(str::to_string),
                None,
            )?;
            // A per-request header replaces the client's default bearer,
            // so the issued key wins over anything the environment put in
            // OPENAI_API_KEY. The header is installed even for the
            // keyless placeholder: its name joins the transport's cache
            // identity only when the map is non-empty, so a placeholder
            // without it would hash the first recorded request under an
            // identity no later lookup uses.
            let mut headers = BTreeMap::new();
            headers.insert(
                "Authorization".to_string(),
                key.map(|key| format!("Bearer {key}")).unwrap_or_default(),
            );
            client = client.with_extra_headers(&headers)?;
            client = client.with_stream(stream)?;
            Ok(Arc::new(client))
        }
        Transport::Anthropic => {
            let mut client = ClaudeClient::new(
                model.to_string(),
                // Prompt caching is the reason this transport exists: the
                // re-sent conversation prefix becomes a cheap cache read
                // on gateways that honor the breakpoints.
                true,
                max_tokens,
                anthropic_messages_url(gateway_url)?,
                None,
                effort.map(str::to_string),
                None,
            )?;
            if let Some(key) = key {
                client = client.with_api_key(key.to_string());
            }
            Ok(Arc::new(client.with_stream(stream)))
        }
    }
}

/// The messages endpoint for the anthropic transport. A bare gateway
/// origin gains /v1/messages; a base already ending in /v1 gains only the
/// endpoint; a full messages URL is accepted verbatim.
fn anthropic_messages_url(gateway_url: &str) -> Result<String> {
    let trimmed = gateway_url.trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        if trimmed.ends_with("/v1/messages") {
            Ok(trimmed.to_string())
        } else if trimmed.ends_with("/v1") {
            Ok(format!("{trimmed}/messages"))
        } else {
            Ok(format!("{trimmed}/v1/messages"))
        }
    } else {
        anyhow::bail!("invalid EnMaaS gateway url {gateway_url}: no http(s) scheme")
    }
}

/// The gateway base for the OpenAI-compatible client. An EnMaaS gateway
/// serves chat completions under /v1, so a bare origin gains it; a URL
/// with a path is left to the endpoint-URL normalization, which accepts
/// /v1, /api/v1, or a path already ending in the endpoint path, and
/// rejects every other prefix.
fn gateway_endpoint_base(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let has_path = trimmed
        .split_once("://")
        .and_then(|(_, rest)| rest.split_once('/'))
        .is_some();
    if has_path {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// Whether the error is the gateway refusing the key. Both transports map
/// 401 and 403 to their authentication variant, and a fresh key fixes
/// either.
fn is_authentication_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<OpenAiCompatError>()
            .is_some_and(|error| matches!(error, OpenAiCompatError::AuthenticationError(_)))
            || cause
                .downcast_ref::<ClaudeError>()
                .is_some_and(|error| matches!(error, ClaudeError::AuthenticationError(_)))
    })
}

#[async_trait]
impl AiProvider for EnmaasProvider {
    async fn generate_content(&self, request: AiRequest) -> Result<AiResponse> {
        self.ensure_fresh_key().await?;
        let generation = self.current_generation();
        let first = self.current_inner().generate_content(request.clone()).await;
        match first {
            // Only a managed key can be replaced; a rejected static key is
            // a configuration problem, and the gateway's own authentication
            // error says more than a rotation that cannot happen.
            Err(err) if is_authentication_error(&err) && self.key_source_is_managed() => {
                // The gateway's rejection is the trigger; the rotation may
                // fail on its own account, and the original error must
                // survive that failure rather than be replaced by it. The
                // prefix keeps the warning attributable to a patch and
                // stage while concurrent reviews run.
                tracing::warn!(
                    "{}EnMaaS gateway rejected the key ({err:#}); re-issuing and retrying once",
                    crate::ai::get_log_prefix()
                );
                self.rotate_after_rejection(generation)
                    .await
                    .map_err(|rotation| {
                        rotation.context(format!("after gateway rejection: {err:#}"))
                    })?;
                self.current_inner().generate_content(request).await
            }
            other => other,
        }
    }

    fn get_capabilities(&self) -> ProviderCapabilities {
        // Delegated: the transports know their own context window, and the
        // anthropic one's is not the OpenAI-compatible default.
        self.current_inner().get_capabilities()
    }

    fn cache_identity(&self) -> String {
        // Delegated to the inner client so response-cache entries survive a
        // rotation: the identity covers the model, gateway, and output cap,
        // none of which a rotation changes — including the first one,
        // because the keyless placeholder installs the same Authorization
        // header name every issued client carries.
        self.current_inner().cache_identity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_request() -> AiRequest {
        AiRequest::default()
    }

    #[test]
    fn gateway_url_joiners_accept_only_the_documented_shapes() {
        // The chat base: a bare origin gains /v1; /v1 and /api/v1 pass
        // through for the endpoint normalizer; anything else keeps its
        // path for the normalizer to accept or reject.
        assert_eq!(
            gateway_endpoint_base("https://gw.example"),
            "https://gw.example/v1"
        );
        assert_eq!(
            gateway_endpoint_base("https://gw.example/"),
            "https://gw.example/v1"
        );
        assert_eq!(
            gateway_endpoint_base("https://gw.example/v1"),
            "https://gw.example/v1"
        );
        assert_eq!(
            gateway_endpoint_base("https://gw.example/api/v1"),
            "https://gw.example/api/v1"
        );

        // The anthropic endpoint: bare origin and /v1 base gain the
        // messages path; a full messages URL is taken verbatim; anything
        // without a scheme is refused.
        assert_eq!(
            anthropic_messages_url("https://gw.example").unwrap(),
            "https://gw.example/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://gw.example/v1").unwrap(),
            "https://gw.example/v1/messages"
        );
        assert_eq!(
            anthropic_messages_url("https://gw.example/v1/messages").unwrap(),
            "https://gw.example/v1/messages"
        );
        assert!(anthropic_messages_url("gw.example").is_err());
    }

    #[test]
    fn issuance_statuses_classify_for_the_retry_stack() {
        use crate::ai::{AiErrorClass, classify_ai_error};
        use reqwest::StatusCode;

        let classified = |status: StatusCode| {
            let error: anyhow::Error =
                classify_issuance_status(status, "detail".to_string()).into();
            classify_ai_error(&error)
        };
        assert!(matches!(
            classified(StatusCode::TOO_MANY_REQUESTS),
            AiErrorClass::RateLimit { .. }
        ));
        assert!(matches!(
            classified(StatusCode::BAD_GATEWAY),
            AiErrorClass::Transient { .. }
        ));
        assert!(matches!(
            classified(StatusCode::INTERNAL_SERVER_ERROR),
            AiErrorClass::Transient { .. }
        ));
        // A request the management API refuses on its merits is a
        // configuration problem; retrying cannot change the answer.
        assert!(matches!(
            classified(StatusCode::UNAUTHORIZED),
            AiErrorClass::Fatal
        ));
        assert!(matches!(
            classified(StatusCode::BAD_REQUEST),
            AiErrorClass::Fatal
        ));
    }

    #[tokio::test]
    async fn a_missing_management_token_classifies_fatal() {
        let provider = EnmaasProvider::assemble(
            "test-model".to_string(),
            128_000,
            1024,
            10,
            "http://gateway.example".to_string(),
            None,
            false,
            Transport::Chat,
            KeySource::Managed {
                endpoint: "http://management.example/v1/api-keys".to_string(),
                name: Some("sashiko-test".to_string()),
                ephemeral: true,
                expires_in: None,
            },
            None,
        )
        .unwrap();

        let error = provider
            .generate_content(empty_request())
            .await
            .expect_err("issuance without a token must fail the request");

        assert!(matches!(
            crate::ai::classify_ai_error(&error),
            crate::ai::AiErrorClass::Fatal
        ));
    }

    #[tokio::test]
    async fn an_unreachable_issuance_endpoint_classifies_transient() {
        // Port 1 refuses connections immediately, standing in for a
        // management endpoint that is down.
        let provider = EnmaasProvider::assemble(
            "test-model".to_string(),
            128_000,
            1024,
            10,
            "http://gateway.example".to_string(),
            None,
            false,
            Transport::Chat,
            KeySource::Managed {
                endpoint: "http://127.0.0.1:1/v1/api-keys".to_string(),
                name: Some("sashiko-test".to_string()),
                ephemeral: true,
                expires_in: None,
            },
            Some("management-token".to_string()),
        )
        .unwrap();

        let error = provider
            .generate_content(empty_request())
            .await
            .expect_err("issuance against a dead endpoint must fail the request");

        assert!(matches!(
            crate::ai::classify_ai_error(&error),
            crate::ai::AiErrorClass::Transient { .. }
        ));
    }

    #[test]
    fn a_regular_key_without_a_name_is_refused_at_construction() {
        let error = EnmaasProvider::assemble(
            "test-model".to_string(),
            128_000,
            1024,
            10,
            "http://gateway.example".to_string(),
            None,
            false,
            Transport::Chat,
            KeySource::Managed {
                endpoint: "http://management.example/v1/api-keys".to_string(),
                name: None,
                ephemeral: false,
                expires_in: None,
            },
            Some("management-token".to_string()),
        )
        .err()
        .expect("constructing a nameless regular key should fail");
        assert!(
            error.to_string().contains("key_name"),
            "unexpected error: {error}"
        );
    }

    /// The mock-server tests, which need axum and so the server feature.
    #[cfg(feature = "server")]
    mod mocks {
        use super::*;

        use axum::extract::State;
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::{Json, Router};
        use std::sync::Mutex;
        use tokio::net::TcpListener;

        /// A key the issuance mock will hand out, and when it expires.
        type ScriptedKey = (String, Option<DateTime<Utc>>);
        /// The state the issuance mock shares with its handler: the keys
        /// left to hand out, the request bodies it has seen, and the key
        /// ids it has been asked to revoke.
        type ManagementState = (
            Arc<Mutex<Vec<ScriptedKey>>>,
            Arc<Mutex<Vec<Value>>>,
            Arc<Mutex<Vec<String>>>,
        );
        /// The state the gateway mock shares with its handler: the
        /// accepted keys and the bearer headers it has seen.
        type GatewayState = (Vec<String>, Arc<Mutex<Vec<String>>>);

        /// A key-issuance mock handing out the scripted keys in order and
        /// remembering the request bodies it was called with.
        struct ManagementMock {
            url: String,
            calls: Arc<Mutex<Vec<Value>>>,
            /// The key ids DELETEd through /v1/api-keys/{id}.
            revocations: Arc<Mutex<Vec<String>>>,
        }

        impl ManagementMock {
            async fn start(keys: Vec<ScriptedKey>) -> Self {
                let calls = Arc::new(Mutex::new(Vec::new()));
                let revocations = Arc::new(Mutex::new(Vec::new()));
                let remaining = Arc::new(Mutex::new(keys));
                let state: ManagementState = (
                    Arc::clone(&remaining),
                    Arc::clone(&calls),
                    Arc::clone(&revocations),
                );
                let app = Router::new()
                    .route(
                        "/v1/api-keys",
                        axum::routing::post(
                            |State((remaining, calls, _)): State<ManagementState>,
                             body: Option<Json<Value>>| async move {
                                calls
                                    .lock()
                                    .unwrap()
                                    .push(body.map(|Json(value)| value).unwrap_or(Value::Null));
                                // Handed out in the order the test scripted
                                // them, so the front of the queue is the next
                                // key. The id derives from the key so a test
                                // can name the key a revocation targeted.
                                let next = {
                                    let mut queue = remaining.lock().unwrap();
                                    if queue.is_empty() {
                                        None
                                    } else {
                                        Some(queue.remove(0))
                                    }
                                };
                                match next {
                                    Some((key, expires_at)) => (
                                        StatusCode::CREATED,
                                        Json(serde_json::json!({
                                            "key": key,
                                            "id": format!("id-{key}"),
                                            "expiresAt": expires_at.map(|stamp| stamp.to_rfc3339()),
                                        })),
                                    ),
                                    None => (
                                        StatusCode::INTERNAL_SERVER_ERROR,
                                        Json(serde_json::json!({"error": "no keys left"})),
                                    ),
                                }
                            },
                        ),
                    )
                    .route(
                        "/v1/api-keys/{id}",
                        axum::routing::delete(
                            |State((_, _, revocations)): State<ManagementState>,
                             axum::extract::Path(id): axum::extract::Path<String>| async move {
                                revocations.lock().unwrap().push(id);
                                StatusCode::NO_CONTENT
                            },
                        ),
                    );
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                tokio::spawn(async move {
                    axum::serve(listener, app.with_state(state)).await.unwrap();
                });
                Self {
                    url,
                    calls,
                    revocations,
                }
            }
        }

        /// A gateway mock accepting only the named keys and capturing the
        /// Authorization header of every request.
        struct GatewayMock {
            url: String,
            seen_bearers: Arc<Mutex<Vec<String>>>,
        }

        /// The gateway handler, named because axum needs an async fn for the
        /// multi-extractor form.
        async fn gateway_handler(
            State((accepted, seen)): State<GatewayState>,
            headers: HeaderMap,
        ) -> axum::response::Response {
            let bearer = headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            if let Some(bearer) = &bearer {
                seen.lock().unwrap().push(bearer.clone());
            }
            let valid = bearer
                .as_deref()
                .and_then(|value| value.strip_prefix("Bearer "))
                .is_some_and(|key| accepted.iter().any(|k| k == key));
            if !valid {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": {"message": "invalid key", "type": "invalid_request_error"}
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": "chatcmpl-test",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                })),
            )
                .into_response()
        }

        impl GatewayMock {
            async fn start(accepted_keys: Vec<&str>) -> Self {
                let seen = Arc::new(Mutex::new(Vec::new()));
                let state = (
                    accepted_keys
                        .into_iter()
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                    Arc::clone(&seen),
                );
                let app = Router::new().route(
                    "/v1/chat/completions",
                    axum::routing::post(gateway_handler).with_state(state),
                );
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
                Self {
                    url,
                    seen_bearers: seen,
                }
            }
        }

        fn managed_provider(management_url: &str, gateway_url: &str) -> Result<EnmaasProvider> {
            managed_provider_with_transport(management_url, gateway_url, Transport::Chat)
        }

        fn managed_provider_with_transport(
            management_url: &str,
            gateway_url: &str,
            transport: Transport,
        ) -> Result<EnmaasProvider> {
            EnmaasProvider::assemble(
                "test-model".to_string(),
                128_000,
                1024,
                10,
                gateway_url.to_string(),
                None,
                false,
                transport,
                KeySource::Managed {
                    endpoint: format!("{management_url}/v1/api-keys"),
                    name: Some("sashiko-test".to_string()),
                    ephemeral: true,
                    expires_in: Some("1h".to_string()),
                },
                Some("management-token".to_string()),
            )
        }

        /// An Anthropic-protocol gateway mock accepting only the named keys,
        /// capturing the x-api-key header and request body of every request.
        struct AnthropicGatewayMock {
            url: String,
            seen_keys: Arc<Mutex<Vec<String>>>,
            bodies: Arc<Mutex<Vec<String>>>,
        }

        /// The state the anthropic gateway mock shares with its handler.
        type AnthropicGatewayState = (
            Vec<String>,
            Arc<Mutex<Vec<String>>>,
            Arc<Mutex<Vec<String>>>,
        );

        async fn anthropic_gateway_handler(
            State((accepted, seen_keys, bodies)): State<AnthropicGatewayState>,
            headers: HeaderMap,
            body: String,
        ) -> axum::response::Response {
            let key = headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            if let Some(key) = &key {
                seen_keys.lock().unwrap().push(key.clone());
            }
            bodies.lock().unwrap().push(body);
            let valid = key
                .as_deref()
                .is_some_and(|key| accepted.iter().any(|k| k == key));
            if !valid {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "type": "error",
                        "error": {"type": "authentication_error", "message": "invalid x-api-key"}
                    })),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "id": "msg_test",
                    "content": [{"type": "text", "text": "ok"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 10, "output_tokens": 5}
                })),
            )
                .into_response()
        }

        impl AnthropicGatewayMock {
            async fn start(accepted_keys: Vec<&str>) -> Self {
                let seen_keys = Arc::new(Mutex::new(Vec::new()));
                let bodies = Arc::new(Mutex::new(Vec::new()));
                let state = (
                    accepted_keys
                        .into_iter()
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                    Arc::clone(&seen_keys),
                    Arc::clone(&bodies),
                );
                let app = Router::new().route(
                    "/v1/messages",
                    axum::routing::post(anthropic_gateway_handler).with_state(state),
                );
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
                Self {
                    url,
                    seen_keys,
                    bodies,
                }
            }
        }

        #[tokio::test]
        async fn an_anthropic_request_sends_the_issued_key_and_caches_the_prefix() {
            let management = ManagementMock::start(vec![("sk-oai-one".to_string(), None)]).await;
            let gateway = AnthropicGatewayMock::start(vec!["sk-oai-one"]).await;
            let provider = managed_provider_with_transport(
                &management.url,
                &gateway.url,
                Transport::Anthropic,
            )
            .unwrap();

            let request = AiRequest {
                system: Some("review the patch".to_string()),
                ..AiRequest::default()
            };
            provider.generate_content(request).await.unwrap();

            assert_eq!(gateway.seen_keys.lock().unwrap().as_slice(), ["sk-oai-one"]);
            // The anthropic transport exists for prompt caching, so the
            // request must carry the breakpoints the gateway caches by.
            let bodies = gateway.bodies.lock().unwrap();
            assert!(
                bodies.iter().any(|body| body.contains("cache_control")),
                "the anthropic request carried no cache_control marker"
            );
        }

        #[tokio::test]
        async fn an_anthropic_authentication_failure_rotates_the_key() {
            let management = ManagementMock::start(vec![
                ("sk-oai-stale".to_string(), None),
                ("sk-oai-fresh".to_string(), None),
            ])
            .await;
            let gateway = AnthropicGatewayMock::start(vec!["sk-oai-fresh"]).await;
            let provider = managed_provider_with_transport(
                &management.url,
                &gateway.url,
                Transport::Anthropic,
            )
            .unwrap();

            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_keys.lock().unwrap().as_slice(),
                ["sk-oai-stale", "sk-oai-fresh"]
            );
            assert_eq!(management.calls.lock().unwrap().len(), 2);
        }

        #[tokio::test]
        async fn a_server_error_from_issuance_classifies_transient() {
            // The mock with no scripted keys answers 500; the failure must
            // reach the retry classifier as transient so a momentary
            // management-API blip is retried rather than failing the
            // review outright.
            let management = ManagementMock::start(vec![]).await;
            let gateway = GatewayMock::start(vec!["sk-oai-unused"]).await;
            let provider = managed_provider(&management.url, &gateway.url).unwrap();

            let error = provider
                .generate_content(empty_request())
                .await
                .expect_err("issuance against a failing management API must fail");

            assert!(matches!(
                crate::ai::classify_ai_error(&error),
                crate::ai::AiErrorClass::Transient { .. }
            ));
        }

        #[test]
        fn the_chat_identity_survives_the_first_issuance() {
            // The response cache hashes a request before the inner provider
            // runs, and the first issuance rotates the inner inside that
            // call, so a placeholder that hashes differently from an issued
            // client orphans the first recorded row.
            let placeholder = build_transport_inner(
                Transport::Chat,
                "http://gateway.example",
                "test-model",
                128_000,
                1024,
                10,
                None,
                false,
                None,
            )
            .unwrap();
            let issued = build_transport_inner(
                Transport::Chat,
                "http://gateway.example",
                "test-model",
                128_000,
                1024,
                10,
                None,
                false,
                Some("sk-oai-one"),
            )
            .unwrap();
            assert_eq!(
                placeholder.cache_identity(),
                issued.cache_identity(),
                "the placeholder must hash like an issued client"
            );
            // The header value itself must not leak into the identity, or
            // every rotation would invalidate the cache.
            let reissued = build_transport_inner(
                Transport::Chat,
                "http://gateway.example",
                "test-model",
                128_000,
                1024,
                10,
                None,
                false,
                Some("sk-oai-two"),
            )
            .unwrap();
            assert_eq!(issued.cache_identity(), reissued.cache_identity());
        }

        #[tokio::test]
        async fn concurrent_first_requests_share_one_issuance() {
            // Four requests race on the empty placeholder key. With one
            // scripted key, a herd of independent rotations would drain the
            // script and fail three of them; single-flight must mint one
            // key and serve all four.
            let management = ManagementMock::start(vec![("sk-oai-one".to_string(), None)]).await;
            let gateway = GatewayMock::start(vec!["sk-oai-one"]).await;
            let provider = Arc::new(managed_provider(&management.url, &gateway.url).unwrap());

            let mut requests = Vec::new();
            for _ in 0..4 {
                let provider = Arc::clone(&provider);
                requests.push(tokio::spawn(async move {
                    provider.generate_content(empty_request()).await
                }));
            }
            for request in requests {
                request.await.unwrap().unwrap();
            }

            assert_eq!(management.calls.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_superseded_regular_key_is_revoked() {
            // Ephemeral keys expire on their own; a superseded regular key
            // stays valid until revoked, so the rotation that replaces it
            // must revoke it. The first key is scripted to expire inside
            // the refresh margin, so the second request replaces it.
            let expiring = Utc::now() + chrono::Duration::seconds(60);
            let management = ManagementMock::start(vec![
                ("sk-oai-first".to_string(), Some(expiring)),
                ("sk-oai-second".to_string(), None),
            ])
            .await;
            let gateway = GatewayMock::start(vec!["sk-oai-first", "sk-oai-second"]).await;
            let provider = EnmaasProvider::assemble(
                "test-model".to_string(),
                128_000,
                1024,
                10,
                gateway.url.clone(),
                None,
                false,
                Transport::Chat,
                KeySource::Managed {
                    endpoint: format!("{}/v1/api-keys", management.url),
                    name: Some("sashiko-test".to_string()),
                    ephemeral: false,
                    expires_in: None,
                },
                Some("management-token".to_string()),
            )
            .unwrap();

            provider.generate_content(empty_request()).await.unwrap();
            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-first", "Bearer sk-oai-second"]
            );
            assert_eq!(
                management.revocations.lock().unwrap().as_slice(),
                ["id-sk-oai-first"]
            );
        }

        #[tokio::test]
        async fn a_request_sends_the_issued_key_as_the_gateway_bearer() {
            let management = ManagementMock::start(vec![("sk-oai-one".to_string(), None)]).await;
            let gateway = GatewayMock::start(vec!["sk-oai-one"]).await;
            let provider = managed_provider(&management.url, &gateway.url).unwrap();

            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-one"]
            );
            assert_eq!(management.calls.lock().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_second_rejection_after_rotation_surfaces_as_an_error() {
            // The gateway accepts nothing: the first key is rejected,
            // rotated, and its replacement is rejected too. The retry
            // happens once, so the second rejection must surface as the
            // request's failure rather than loop through issuances.
            let management = ManagementMock::start(vec![
                ("sk-oai-stale".to_string(), None),
                ("sk-oai-fresh".to_string(), None),
            ])
            .await;
            let gateway = GatewayMock::start(vec![]).await;
            let provider = managed_provider(&management.url, &gateway.url).unwrap();

            let error = provider
                .generate_content(empty_request())
                .await
                .expect_err("a twice-rejected key must fail the request");

            assert!(
                is_authentication_error(&error),
                "the second rejection should surface as an authentication error: {error}"
            );
            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-stale", "Bearer sk-oai-fresh"]
            );
            assert_eq!(management.calls.lock().unwrap().len(), 2);
        }

        #[tokio::test]
        async fn an_authentication_failure_rotates_the_key_and_retries_once() {
            // The mock hands out the stale key first and the valid one second;
            // the gateway accepts only the second.
            let management = ManagementMock::start(vec![
                ("sk-oai-stale".to_string(), None),
                ("sk-oai-fresh".to_string(), None),
            ])
            .await;
            let gateway = GatewayMock::start(vec!["sk-oai-fresh"]).await;
            let provider = managed_provider(&management.url, &gateway.url).unwrap();

            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-stale", "Bearer sk-oai-fresh"]
            );
            assert_eq!(management.calls.lock().unwrap().len(), 2);
        }

        #[tokio::test]
        async fn a_rejected_static_key_surfaces_the_gateway_error_without_rotating() {
            // The gateway accepts nothing, so the static key is rejected.
            // The failure must be the gateway's own authentication error;
            // attempting a rotation that cannot happen would replace it
            // with a message about the management API instead.
            let management = ManagementMock::start(vec![]).await;
            let gateway = GatewayMock::start(vec![]).await;
            let provider = EnmaasProvider::assemble(
                "test-model".to_string(),
                128_000,
                1024,
                10,
                gateway.url.clone(),
                None,
                false,
                Transport::Chat,
                KeySource::Static("sk-oai-static".to_string()),
                None,
            )
            .unwrap();

            let error = provider
                .generate_content(empty_request())
                .await
                .expect_err("a rejected key must fail the request");

            // The contract: the gateway's own rejection surfaces, and no
            // rotation is attempted against a key that cannot have one.
            assert!(
                is_authentication_error(&error),
                "the rejection should surface as an authentication error: {error}"
            );
            assert!(management.calls.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_key_near_expiry_is_replaced_before_the_next_request() {
            // Sixty seconds out is inside the five-minute refresh margin.
            let expiring = Utc::now() + chrono::Duration::seconds(60);
            let management = ManagementMock::start(vec![
                ("sk-oai-soon".to_string(), Some(expiring)),
                ("sk-oai-next".to_string(), None),
            ])
            .await;
            let gateway = GatewayMock::start(vec!["sk-oai-soon", "sk-oai-next"]).await;
            let provider = managed_provider(&management.url, &gateway.url).unwrap();

            provider.generate_content(empty_request()).await.unwrap();
            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-soon", "Bearer sk-oai-next"]
            );
        }

        #[tokio::test]
        async fn a_static_key_never_calls_the_management_api() {
            let management = ManagementMock::start(vec![]).await;
            let gateway = GatewayMock::start(vec!["sk-oai-static"]).await;
            let provider = EnmaasProvider::assemble(
                "test-model".to_string(),
                128_000,
                1024,
                10,
                gateway.url.clone(),
                None,
                false,
                Transport::Chat,
                KeySource::Static("sk-oai-static".to_string()),
                None,
            )
            .unwrap();

            provider.generate_content(empty_request()).await.unwrap();
            provider.generate_content(empty_request()).await.unwrap();

            assert_eq!(
                gateway.seen_bearers.lock().unwrap().as_slice(),
                ["Bearer sk-oai-static", "Bearer sk-oai-static"]
            );
            assert!(management.calls.lock().unwrap().is_empty());
        }
    }
}
