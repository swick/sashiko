# Design: Multi-Tenant Daemon (One Process, Many Projects)

## 1. Overview

Sashiko today runs one project per process: `ProjectId` is fixed at startup,
the daemon syncs one tree, and a second codebase is a second instance with
its own configuration, database and port (`src/project.rs`). That rule was
an explicit deferral rather than a conviction —
`designs/DESIGN_MULTI_PROJECT_REVIEW.md` §1.2 lists "Multi-tenancy: one
process serving several projects at once" as a non-goal when the project
dimension was first introduced.

This document lifts that deferral. A daemon serves a set of **tenants**,
where a tenant binds a compile-time project profile to a concrete
repository, tree, and forge binding. The motivating deployment is GNOME:
one daemon covering gitlab.gnome.org repositories (glib, gtk, mutter,
gnome-shell) — but the design is deliberately more general, because the
GNOME shape and the heterogeneous shape differ only in how many tenants
share a project profile:

- Many tenants, one `ProjectId` (the GNOME family): glib, gtk and mutter
  are three tenants of one `gnome` profile — same workflow, same prompt
  bundle, different trees and MR targets.
- Many tenants, many `ProjectId`s: one daemon reviewing Linux patches and
  GNOME merge requests at once.

Going straight to the general model costs little over the family model —
the tenant entity keys on a project selector either way — and it removes
the "one daemon per repo" ceiling that would otherwise cap a GNOME
deployment at exactly the point it wants to grow past.

### 1.1 Goals

1. One daemon serves N tenants; a tenant is (project profile, upstream
   repository, local tree, forge binding, delivery edges).
2. Forge events are routed to tenants by repository; events naming an
   unconfigured repository are rejected explicitly.
3. Per-tenant trees, repo sync, baseline registries, worktrees,
   maintainer/subsystem indexes, and prompt grounding.
4. The tenant is a database dimension, with transparent migration of
   existing single-project databases.
5. Exact backward compatibility: a configuration declaring no tenants is
   one implicit tenant and behaves byte-for-byte like today.
6. Per-tenant review concurrency and LLM quota caps over a shared AI
   provider configuration.

### 1.2 Non-goals

- Runtime-defined projects or workflows. Stages stay in Rust and
   `ProjectId` stays a compile-time enum; adding a project still means
   code. Multi-tenancy multiplies instances of profiles, not profiles.
- Cross-project queries: the UI gains a tenant filter, not joins across
   tenants' reviews.
- Per-tenant AI provider sections, HTTP ports, or UIs.
- Renaming the existing single-project deployment story; `sashiko review`
   local mode is unchanged (see §8).

## 2. Current State (verified)

| Concern | Today | Multi-tenancy needs |
|---|---|---|
| Project selection | `settings.project.kind`, one `Option<ProjectId>` per process; validated once at startup | A project selector per tenant |
| Process scope | One process = one project = one repo = one tree (`src/project.rs`) | N tenants per process |
| Upstream | `ProjectId::upstream()` compile-time constant; `mainline_branch()` likewise | Per-tenant upstream and branch, constants demoted to defaults |
| Tree | `settings.git.repository_path`, a single path | One path per tenant |
| Repo sync | `sashiko repo sync` clones `project.upstream()` to one path (`src/main.rs`, `src/repo_sync.rs`); `check_daemon_tree` checks one tree at startup | Sync and check every tenant |
| Database | 41 tables, no tenant column anywhere; `patchsets` keyed by placeholder id; `forge_outbox` rows carry a repo string | A `tenants` table and a tenant id on the root tables |
| Webhooks | `/api/webhook/{provider}` accepts any correctly signed payload; the payload's repo URL drives a fetch into the single tree, and a repo/tree mismatch surfaces later as "commits not found" | Resolve the tenant from (provider, repo) before ingesting; reject unknown repos |
| Fetching | The fetcher adds remotes and fetches into the one reference tree | Fetch into the routing tenant's tree |
| Review execution | One `BaselineRegistry`, one concurrency semaphore, one `worktree_dir` | Per-tenant registries, worktree subdirectories, global + per-tenant semaphores |
| MAINTAINERS | Singleton index loaded at startup when the project uses one | Per-tenant index, loaded lazily |
| Prompts | Prompt bundle directory per `ProjectId`, installed at startup | Unchanged; tenants sharing a project share the bundle |
| GitHub polling | `forge.repos`, one global list | Per-tenant repo lists |
| Bug access | `projects/<project>/bugs_access.toml`, one file per project | Per-tenant grants (a repo can be more restrictive than its family) |

## 3. Architecture

### 3.1 The tenant model

A **tenant** is the unit of "what is being reviewed". At runtime:

```
Tenant {
    id: TenantId,            // slug, e.g. "glib"
    project: ProjectId,      // workflow + prompt bundle selector
    upstream: Url,           // where repo sync clones and fetches from
    tree: PathBuf,           // the synced reference tree
    mainline_branch: String, // default from ProjectId, overridable
    forge: ForgeBinding,     // provider, api_base, repo path, secrets
    // per-tenant review knobs, see §3.5
}
```

`ProjectId` keeps its meaning — the workflow, prompt bundle, and
project-specific behaviour selector — and loses two jobs: naming the
upstream and naming the tree. `ProjectId::upstream()` and
`mainline_branch()` remain as the defaults a tenant fills in when its
configuration omits them, so existing single-project configurations
derive their tenant without naming anything new.

Tenants sharing a `ProjectId` share everything the profile owns (workflow
stages, prompts, trusted bots, bug access defaults) and differ in
everything the tenant owns (tree, forge binding, subsystem mapping,
quotas).

### 3.2 Configuration

```toml
# Zero [[tenant]] sections: one implicit tenant, exactly today's shape.

[[tenant]]
id = "glib"
project = "gnome"
upstream = "https://gitlab.gnome.org/GNOME/glib.git"
repository_path = "trees/glib"

[tenant.forge]
provider = "gitlab"
api_base = "https://gitlab.gnome.org"
repo = "GNOME/glib"

[[tenant]]
id = "mutter"
project = "gnome"
upstream = "https://gitlab.gnome.org/GNOME/mutter.git"
repository_path = "trees/mutter"

[tenant.forge]
provider = "gitlab"
api_base = "https://gitlab.gnome.org"
repo = "GNOME/mutter"
```

Validation rules at startup:

- Tenant ids are unique and slug-safe (they name worktree and log
  subdirectories).
- `(forge.provider, forge.repo)` bindings are unique — that pair is the
  webhook routing key.
- No two tenants share a `repository_path` or a `forge.repo`; sharing
  either silently merges two review histories.
- Every tenant names a `project`; the top-level `settings.project.kind`
  remains the implicit tenant's project and must agree with any tenant
  that reuses its tree.

Backward compatibility is structural, not behavioral: when no
`[[tenant]]` section exists, the loader synthesizes the implicit tenant
from `project.kind`, `git.repository_path`, `git.custom_remotes`, and the
global `[forge]` section. Every code path below then sees one tenant, and
the production Linux and Sashiko deployments must be observably
identical to today (asserted by reusing the existing single-project test
fixtures unchanged).

### 3.3 Database

A new `tenants` table holds the tenant registry (id, slug, project,
upstream, created_at). The tenant id becomes a column on the root tables
that ingestion creates:

- `patchsets` — the review root; everything review-shaped derives from it
  by join (`patches`, `reviews`, `findings`, `ai_interactions`,
  `tool_usages`).
- `fetch_queue` — the fetcher must know which tree to fetch into before a
  patchset exists.
- `forge_outbox` and `forge_comments` — delivery and prior-version
  feedback resolve their API endpoint and credentials per tenant.
- `threads` — lore/NNTP ingestion is per-tenant (a mailing-list tenant
  binds its lists).
- `bugs` — the pre-existing bug pipeline is per-tenant so bug access and
  embargo state scope to a repository, not just a project.

Columns are added nullable in one migration, backfilled with the implicit
tenant, then constrained NOT NULL, following `DESIGN_DB_MIGRATIONS.md`.
`make check-db-invariants` gains invariants for the new dimension: every
patchset row resolves to a tenant; every tenant's forge binding matches
the configuration it was created from.

Placeholder patchset ids (e.g. `mr-<n>-<range>@sashiko.local`) gain the
tenant slug as a prefix, since MR numbers from different repositories
collide.

### 3.4 Ingestion and routing

The webhook handler resolves the tenant **before** creating any rows:
`(provider, repository path)` from the payload is looked up in the
configured tenant set. The outcome table is explicit:

| Payload names | Resolution |
|---|---|
| A configured tenant's repo | Route to that tenant |
| No configured tenant | `404`-style rejection, logged — not the today-later "commits not found" fetch failure |

This is also a security improvement: today a correctly signed webhook for
any repository is accepted and fetched into whatever tree the daemon has;
with tenants, the configuration is an explicit allowlist of reviewable
repositories, and an unconfigured repo never reaches the fetcher.

GitHub PR polling reconciles per-tenant repo lists (`forge.repos` moves
under the tenant's forge binding). Mailing-list ingestion binds lists to
a tenant; the per-project `mailing_lists.toml` remains the policy file a
tenant with list ingestion selects.

### 3.5 Trees, sync, and review execution

- `sashiko repo sync` syncs every configured tenant (bounded parallelism;
  each tenant's seed strategy comes from its project), and gains
  `--tenant <id>`. Startup runs `check_daemon_tree` per tenant.
- The `Reviewer` holds one `BaselineRegistry` per tenant (baselines are
  tree-local facts) and scopes worktrees under `worktree_dir/<tenant>/`.
- The MAINTAINERS/subsystem indexes load per tenant, lazily, and only for
  tenants whose project uses them — a GNOME daemon must not pay the Linux
  index cost, and a Linux tenant must not share an index with anything.
- Concurrency: the global review semaphore remains (host capacity), with
  an optional per-tenant cap so one noisy repository cannot starve the
  others. The LLM quota manager partitions per tenant the same way.

### 3.6 Delivery

`forge_outbox` rows carry the tenant; the outbox worker resolves the API
base, credentials, and target project from the tenant's forge binding
rather than from a global GitHub-only configuration. This composes with
the GitLab outbound delivery design (separate document): that design
defines how a comment reaches a GitLab instance, this one defines which
tenant's binding it is sent through.

Outbound email keeps the per-project mailing list policy, resolved
through the tenant's project.

### 3.7 UI and API

List endpoints gain an optional tenant filter; the patchset list shows
the tenant slug. Existing subject slugs already embed the repo name
(`repo-<mr>`), so display continuity mostly comes for free. No cross-
tenant queries are added.

## 4. Rollout Plan

1. **Tenant entity and compatibility.** `Tenant` type, config loading
   with the implicit-tenant fallback, `tenants` table and root-table
   columns with backfill. One visible tenant everywhere; all existing
   tests pass unchanged.
2. **Routing and execution scoping.** Webhook/polling tenant resolution,
   per-tenant fetch trees, sync, baseline registries, worktrees, and
   indexes. A two-tenant integration fixture (two trees, two forge
   bindings, one daemon) proves the isolation.
3. **Quotas and polish.** Per-tenant concurrency and LLM caps, per-tenant
   webhook secrets, UI filters, `check-db-invariants` extensions.

The GitLab outbound delivery work is independent of this document and
smaller; the GNOME pilot consumes both plus a `gnome` project profile.

## 5. Security Considerations

- The tenant configuration doubles as the forge input allowlist (§3.4);
  the untrusted-input-boundary review procedure should grow a check that
  ingestion rejects repos outside it.
- Webhook signing secrets become per-tenant. A single global secret means
  one leaked secret reaches every tenant's ingestion; per-tenant secrets
  bound the blast radius.
- Bug access grants and embargo state scope per tenant, since a
  repository can carry restrictions its project family does not.
- Quota isolation (§3.5) is also a denial-of-service boundary: a flood of
  MRs on one repository must not consume the other tenants' review
  budget.

## 6. Testing Strategy

- Config compatibility: an old `Settings.toml` parses to exactly one
  implicit tenant with today's fields; tenant validation rules get unit
  tests (duplicate ids, shared trees, duplicate forge bindings).
- Routing: the webhook handler's tenant resolution table, including the
  unknown-repo rejection.
- Migrations: backfill correctness and the new invariants under
  `make check-db-invariants`.
- Integration: a fixture daemon with two tenants reviewing two small
  fixtures concurrently, asserting worktree, baseline, and outbox
  isolation. The existing single-project fixtures run unchanged as the
  compatibility proof.

## 7. Relationship to Other Designs

- Supersedes the multi-tenancy non-goal in
  `designs/DESIGN_MULTI_PROJECT_REVIEW.md` §1.2; that document's typed
  `ProjectId` and per-project workflow fork remain the foundation this
  builds on.
- Composes with the GitLab outbound delivery design (routing targets)
  and the planned GNOME project profile and runtime harness designs
  (first consumers).

## 8. Open Questions

- **Local review.** `sashiko review` reviews the checkout it runs in; the
  checkout's remote URL could imply a tenant, or the flag stays
  `--project`-only. Decide when a second GNOME repo actually wants local
  review.
- **Authority and prior feedback.** `ContributorAuthority` is per-project
  today; GitLab prior-version feedback is per-repo, hence per-tenant.
  Whether authority scores stay per-project or split per-tenant is a
  quality question to settle with the versioned benchmark suite.
- **Scale ceiling.** Hundreds of GNOME repositories in one daemon means
  hundreds of trees; the disk and sync scheduling budget decides when a
  daemon splits, and the answer may just be "run two daemons".
