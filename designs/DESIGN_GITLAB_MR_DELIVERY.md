# Design: GitLab Merge-Request Delivery

## 1. Overview & Motivation

GitLab ingestion works today: the GitLab forge provider parses merge-request
hooks on /api/webhook/gitlab, verifies signing tokens (Standard Webhooks
HMAC-SHA256, GitLab 19+, or the legacy X-Gitlab-Token), and reads the
repository URL from the payload, so a self-hosted instance such as
gitlab.gnome.org parses like gitlab.com. Delivery does not work: review
results only ever reach GitHub.

The seam is already half-built. queue_forge_pr_comment infers the provider
from the merge-request URL ("gitlab" when the URL contains it) and queues
forge_outbox rows for GitLab merge requests; the outbox worker then marks
those rows permanently failed with "unsupported forge provider" because
posting is a hardcoded call against api.github.com. This document specifies
the other half: posting review results to merge requests on any GitLab
instance, plus the feedback and reconciliation paths a deployment actually
needs.

## 2. Current State (verified)

| Concern | Today |
|---|---|
| Outbox queueing | GitLab entries are queued with provider "gitlab" and a repo slug from extract_owner_repo_from_mr_url, which already handles GitLab /-/ URLs and yields e.g. GNOME/glib |
| Outbox posting | Worker rejects any provider other than "github" (src/worker/forge.rs); the GitHub poster, its token resolution (GitHub App or api_token), and GITHUB_API_BASE are inline in the worker loop |
| API base | Hardcoded GitHub constant; no configurable base for either provider |
| Comment body | compose_pr_review_comment produces provider-agnostic markdown; subjects use the GitLab !N form via format_mr_subject |
| Inbound actions | GitLabForge::review_intent returns Review for every merge-request hook: parse_payload reports object_kind ("merge_request") as the action, not object_attributes.action, so close/merge/approval hooks are also reviewed — contrary to what docs/GITLAB_SETUP.md describes |
| Drafts | Draft state is not captured by parsing at all |
| Prior-version feedback | fetch_github_pr_feedback and the forge_comments table serve GitHub only |
| Missed-webhook reconciliation | GitHub Pulls API polling with per-repo watermarks; nothing for GitLab |
| Settings | ForgeSettings carries api_token, webhook_secret, and GitHub App fields; no api_base, no GitLab-specific credentials |

## 3. Configuration

A GitLab binding names the instance and its credentials. In the
single-tenant shape it extends the existing [forge] section; in the
multi-tenant shape (DESIGN_MULTI_TENANT_DAEMON.md) it is the tenant's
forge binding:

```toml
[forge]
provider = "gitlab"
api_base = "https://gitlab.gnome.org"   # default: https://gitlab.com
api_token = "glpat-..."                 # personal, group, or project access token
bot_login = "sashiko-bot"               # for self-identification, see §7

# Optional: how findings are delivered
comment_mode = "summary"                # "summary" | "inline" | "both"
skip_drafts = true                      # do not review draft MRs
```

The token needs the api scope and Developer access on the target projects
(enough to read versions and create notes and discussions). bot_login is
the account the token belongs to; it identifies which merge-request
comments are Sashiko's own when prior-version feedback is fetched.

## 4. Posting Path

The inline GitHub call in the outbox worker becomes a per-provider poster:
each provider resolves its own credentials and endpoint, and the worker
loop dispatches on the entry's provider column, which already carries the
right value. The outbox retry, backoff, and permanent-failure
classification are provider-agnostic and are reused as-is.

The GitLab poster writes a merge-request note:

- POST {api_base}/api/v4/projects/{urlencoded slug}/merge_requests/{iid}/notes
- Authentication: PRIVATE-TOKEN header
- The slug is the outbox repo column (already GNOME/glib form),
  percent-encoded per GitLab's project-path rules; subgroups are preserved.
- The body is the existing compose_pr_review_comment markdown; GitLab
  renders it natively.

Failure mapping: 404 and 400 are permanent (wrong project, vanished merge
request); 429 and 5xx are retried with the existing backoff, honoring
Retry-After when present. The token is never logged; it gets the same
redaction treatment as the other provider credentials.

## 5. Inline Discussions

Beyond GitHub parity (one summary note), GitLab supports position-anchored
discussions on diff lines:

- POST {api_base}/api/v4/projects/{slug}/merge_requests/{iid}/discussions
  with a position object: base_sha, start_sha, head_sha, position_type
  "text", new_path, old_path, and new_line or old_line (or line_range).
- Findings already carry file and line; the SHAs come from the patchset
  row, so every input is present.
- comment_mode selects: "summary" (default, exact current behavior),
  "inline" (one discussion per finding, no summary note), or "both".
- A position GitLab rejects (the line moved between versions) degrades to
  a summary-note bullet for that finding rather than losing it.

## 6. Inbound Narrowing and Draft Policy

Parsing gains the two fields review_intent needs:

- object_attributes.action: open, update, and reopen are reviewed; close,
  merge, approved, unapproved, and mark_as_ready are skipped, aligning the
  code with what docs/GITLAB_SETUP.md already promises.
- object_attributes.oldrev (on update): head-commit comparison so a
  relabeled or retitled merge request is not re-reviewed, the same
  discrimination the GitHub provider already does.
- Draft state: draft merge requests are skipped while skip_drafts is set
  (default), and a draft marked ready arrives as an update carrying new
  commits and is reviewed then. The docs must be corrected alongside the
  code either way: today every hook is reviewed.

## 7. Label-Based Review Gating

Merge requests carry labels, and labels are the natural control surface
for whether Sashiko reviews at all — both to opt a pilot in quietly and
to let a maintainer or contributor opt a specific merge request out.

Per-tenant policy, alongside skip_drafts:

```toml
[forge.review_policy]
mode = "opt-in"                       # "all" (default) | "opt-in" | "opt-out"
review_labels = ["sashiko-review"]    # opt-in: review only MRs carrying one
skip_labels = ["no-ai-review"]        # opt-out: review all MRs except these
```

- **all** (default): every merge request is reviewed — today's behavior,
  so existing deployments change nothing.
- **opt-in**: only merge requests carrying one of review_labels are
  reviewed. This is the pilot default posture: a GNOME repository starts
  with zero review traffic and gains it one labeled merge request at a
  time.
- **opt-out**: everything is reviewed except merge requests carrying one
  of skip_labels — the posture of a deployment that is already trusted
  but must respect per-merge-request withdrawal.

Mechanics:

- The merge-request hook carries the label set
  (object_attributes.labels); parse captures it, and the webhook
  handler's existing skip path returns the "ignored" response for gated
  merge requests before any rows are created.
- A label change is a review trigger of its own: in opt-in mode, adding
  a review label to an already-open merge request must review it even
  when no commit arrived — the update hook's changes.labels previous and
  current arrays decide, the same discrimination oldrev does for commits.
  Label-add therefore joins open/update-with-new-commits as a Review
  action; label-remove is a Skip.
- In opt-in mode, removing the label withdraws consent: any queued but
  unstarted review for that merge request is cancelled, and later pushes
  are ignored until the label returns. An in-flight review finishes (its
  result is still delivered) — cancellation only reaches what has not
  started, keeping the ingestion-state machine simple.
- Reconciliation polling applies the same gate: the merge-request list
  endpoint returns labels, so the poller filters before queueing and
  misses nothing the webhook path would have skipped.
- Labels are untrusted webhook input and gate ingestion only: anyone who
  can label can request reviews, bounded by the existing deduplication
  and per-tenant quotas, and never by credentials or access grants.

The mechanism is provider-neutral in shape (GitHub pull-request webhooks
carry labels too); it is specified for GitLab here because that is where
the pilot needs it, and the GitHub provider can adopt the same policy
table when a deployment asks for it.

## 8. Prior-Version Feedback

fetch_gitlab_mr_feedback mirrors fetch_github_pr_feedback:

- GET .../merge_requests/{iid}/versions and .../merge_requests/{iid}/notes
  (paginated, reverse chronological).
- Notes are mapped into the existing forge_comments rows with provider
  "gitlab", keyed by merge request and version.
- Notes authored by bot_login or carrying the Sashiko review header are
  dropped as Sashiko's own output, exactly as the GitHub path does with
  is_sashiko_pr_review_comment.
- The rows then feed the unchanged prior-version verification,
  attribution, and suppression pipeline.

## 9. Reconciliation Polling

poll_gitlab_projects_once mirrors the GitHub Pulls polling:

- GET .../projects/{slug}/merge_requests?state=opened&order_by=updated_at
  with an updated_after watermark per project.
- Catches missed webhooks, drafts that became ready, and force pushes,
  reusing the ingestion-state deduplication the GitHub poller uses.
- Runs on the same forge worker schedule (poll_interval_secs), per tenant
  in the multi-tenant shape.

## 10. Testing

- A mock GitLab server (axum, like the existing GitHub mock in the forge
  worker tests) covering: note posting, discussion positions, version and
  note pagination, 429/404/400 paths, draft skipping, action narrowing,
  and the label policy table (opt-in gate, label-add trigger, label-remove
  withdrawal and queued-review cancellation).
- Permanent-failure and retry classification through the real outbox
  worker loop against the mock.
- Manual verification against a real instance with
  scripts/trigger_gitlab_mr_review.sh before the GNOME pilot relies on it.

## 11. Rollout

1. Poster dispatch + Notes API + configuration (this alone unblocks a
   GitLab pilot; queued entries stop failing).
2. Inbound action, oldrev, and draft narrowing, plus label-based review
   gating — the pilot cannot open quietly without it.
3. Inline discussions mode.
4. Prior-version feedback and reconciliation polling.

Each step is independently shippable and leaves the GitHub path untouched.
