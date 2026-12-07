# Design: EnMaaS Provider

## 1. Overview & Motivation

EnMaaS (Enterprise Models-as-a-Service, redhat-et/enmaas-helm) is a
gateway platform deployed on OpenShift/Kubernetes: a Praxis AI gateway
proxying OpenAI- and Anthropic-protocol model endpoints, a MaaS API that
issues and revokes the API keys clients authenticate with, and metering
with per-subject budgets and quotas. Upstream provider credentials stay
in cluster secrets; clients hold EnMaaS keys.

Sashiko's providers take a static key from settings or the environment
and hold it forever. Pointing the OpenAI-compatible provider at an
EnMaaS gateway works today for the wire protocol, but not for the
credential lifecycle: EnMaaS keys expire, and a daemon meant to run for
months must not depend on a human re-pasting a key.

This document specifies `provider = "enmaas"`: the OpenAI-compatible
chat-completions transport against the gateway, plus key issuance and
rotation through the management API.

## 2. Contract (verified against redhat-et/maas-api openapi3.yaml)

- Key creation: POST /v1/api-keys, bearer-authenticated with a
  management token. Request: name (required for regular keys, optional
  for ephemeral), description, expiresIn ("30d", "1h", ...), ephemeral
  (boolean), subscription. Response 201: key (plaintext, shown once),
  id, subscription, createdAt, expiresAt (RFC 3339).
- Ephemeral keys have a one-hour enforced maximum expiration — the
  natural shape for a daemon: issue short-lived, rotate before expiry,
  and a leaked key dies within the hour.
- The gateway serves OpenAI-compatible /v1/chat/completions with
  Authorization: Bearer <key>.
- Deployments mount the management API under host-dependent prefixes,
  so the issuance endpoint must be configurable as a full URL.

## 3. Configuration

```toml
[ai]
provider = "enmaas"
model = "<model served by the gateway>"

[ai.enmaas]
gateway_url = "https://enmaas-gateway.example"     # serves /v1/chat/completions
management_base_url = "https://enmaas-dashboard.example"
# or, when the deployment mounts the API elsewhere:
# keys_endpoint = "https://enmaas-dashboard.example/maas-api/v1/api-keys"
key_name = "sashiko"          # required for regular keys; optional for ephemeral
ephemeral = true              # default: one-hour keys, rotated
expires_in = "1h"
max_tokens = 8192
context_window_size = 200000  # when the gateway serves a model the
                              # OpenAI-compatible defaults do not know
effort = "medium"
stream = false
```

Credentials come from the environment, never the settings file:

- ENMAAS_MANAGEMENT_TOKEN — the management API bearer, from the
  enmaas-management-api secret. When set, keys are issued and rotated.
- ENMAAS_API_KEY — a static key, for deployments that manage rotation
  outside Sashiko. When only this is set, no management call is ever
  made and the key never expires from Sashiko's perspective.
- Neither set: the provider still builds — the same contract the
  OpenAI-compatible provider gives an instance whose key is missing, which
  is what lets configuration validation and the example settings load
  without environment secrets — and the first request fails with a
  message naming both.

## 4. Provider Shape

src/ai/enmaas.rs. EnMaaSProvider implements AiProvider by wrapping the
existing OpenAiCompatClient:

- The inner client is built with the gateway URL and OpenAiCompatible
  provider type; the current key rides as an Authorization extra header,
  which per-request headers apply over any client default — the same
  override path openai_compat extra_headers already documents.
- Key state is (key, expires_at, inner client) behind a std RwLock.
  Network calls happen outside the lock; the lock guards only the swap,
  so a slow issuance never blocks other requests. Two concurrent
  rotations both succeed and the last swap wins; every issued key is
  valid, so losing a race costs one redundant key, not correctness.
- Rotation triggers:
  1. Lazily before a request when no key is held or the held one
     expires within a five-minute margin.
  2. After an authentication failure (OpenAiCompatError's
     AuthenticationError, which the transport maps 401 and 403 to):
     re-issue once and retry the request. Without this, an expired key
     would classify Fatal and kill the review mid-flight.
- The key value never appears in logs or error messages; management API
  error bodies pass through the same redaction the OpenAI transport
  uses.
- cache_identity and get_capabilities delegate to the inner client, so
  response-cache entries survive rotation: the identity covers model,
  gateway, and output caps, none of which a rotation changes.

Regular (non-ephemeral) keys require a name; that pairing is validated
at construction rather than as a 400 from the management API.

## 5. Testing

An axum mock of both services, following the forge worker's mock
pattern:

- A request sends the issued key as the gateway bearer.
- A 401 from the gateway triggers re-issuance and a successful retry.
- A key near its expiry is re-issued before the next request.
- Static-key mode never calls the management API.
- Construction failures (no credentials, nameless regular key, missing
  URLs) report actionable errors.

## 6. Rollout

One step: the provider, its settings section, its factory arm in
create_provider_from_ai, an example settings file, and the
llm-providers guide section. No other provider changes; the OpenAI
transport is reused untouched.

## 7. The Anthropic Transport

The first deployment exposed the cost of the chat-completions path: a
multi-turn review re-sends its whole conversation every turn, the
OpenAI protocol has no client-side caching, and turns slowed to
minutes once sessions grew past a megabyte of history. The same
gateway served an Anthropic-protocol client (Claude Code) at full
speed, because that protocol carries client-managed cache breakpoints.

The provider therefore gained a transport choice, `api`:

- `"chat"` (default): the OpenAI-compatible client, the baseline any
  gateway serves.
- `"anthropic"`: the existing Claude client against
  {gateway}/v1/messages, with prompt caching on and the issued key
  injected per rotation through a `with_api_key` seam. Authentication
  failures classify the same way on both transports, so rotation and
  the static-key behavior are transport-independent.

The provider stays what it was — the credential lifecycle — and
delegates the conversation to whichever generic client speaks the
protocol the gateway caches. A bare gateway origin gains /v1/messages;
a base ending in /v1 gains only the endpoint; a full messages URL is
accepted verbatim.
