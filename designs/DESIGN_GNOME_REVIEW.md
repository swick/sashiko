# Design: GNOME Code Review Support

## 1. Overview & Motivation

GNOME develops on gitlab.gnome.org: merge-request-first, meson/ninja C and
GJS JavaScript, no mailing-list patch flow. Every existing Sashiko project
reviews patches that arrived by mail or GitHub pull request; GNOME is the
first profile whose primary ingestion, feedback, and delivery edges are
all GitLab merge requests, and the first real consumer of both
DESIGN_MULTI_TENANT_DAEMON.md (one daemon, one GNOME profile, many
repositories) and DESIGN_GITLAB_MR_DELIVERY.md.

The pilot scope is the core platform repositories — glib, mutter, and
gnome-shell — as tenants of a single gnome project profile. They share
review conventions and differ in tree, code notes, and merge-request
targets, which is exactly the tenant split.

## 2. ProjectId::Gnome

A new variant alongside the other pilots:

- as_str: "gnome"; display name: "GNOME"
- mainline branch: "main"
- prompt directory: projects/gnome/prompts/, bundled under "gnome"
- upstream default: https://gitlab.gnome.org/GNOME/glib.git (the reference
  repository for the implicit single-tenant shape; real deployments use
  tenants, which carry their own upstreams per DESIGN_MULTI_TENANT_DAEMON)
- uses_maintainers: false — GNOME has no MAINTAINERS file; per-repo
  maintainer knowledge comes from DOAP files and maintainer notes (§5)
- trusted bots: per-instance GitLab CI and merge-queue accounts (e.g.
  marge-bot), resolved when the pilot names its actual accounts
- mailing lists: an empty projects/gnome/mailing_lists.toml — no list
  ingestion, disable_nntp is the operating mode
- bugs access: projects/gnome/bugs_access.toml, initially empty grants

matches_upstream_url recognizes gitlab.gnome.org paths so repository
detection and tenant validation can classify GNOME checkouts.

## 3. Review Workflow (src/workflows/gnome_patch_review.rs)

Per the fork decision in DESIGN_MULTI_PROJECT_REVIEW.md: an independent
workflow with its own state type and stage tables, sharing only the two
security-critical helpers in guard.rs (sanitize_guide_name,
normalize_stage_name) and the verification shard profile
(VerificationShardProfile in src/workflows/verification_shards.rs), which
already parameterizes the shared verification stages by project.

The template is the newest C pilot workflow (e2fsprogs): pre-screen,
planning, analysis fan-out, consolidation, verification. The GNOME
differences:

- **Two languages in one workflow.** glib and mutter are C; gnome-shell
  is GJS JavaScript over C. Rather than per-tenant stage sets, the
  planner routes files by extension and the analysis prompts cover both:
  GLib-idiomatic C and GJS. A gnome-shell tenant exercises both halves
  in one merge request (JS changes calling new C APIs is a routine
  gnome-shell MR shape and exactly where cross-language review value
  lives).
- **Commit message conventions.** GNOME style, not kernel style:
  imperative subject, no Signed-off-by requirement, "Fixes: #issue"
  GitLab closing syntax. The prompts must not import kernel report rules
  (cover-letter quoting, Fixes: trailer format) wholesale; the e2fsprogs
  prompts are the closer starting point than the kernel ones.
- **Severity calibration** follows the pilot pattern: a defect taxonomy
  section calibrated against GNOME merge-request history (§7), not
  translated from kernel oops/UAF categories.

## 4. Prompt Bundle (projects/gnome/prompts/)

Three layers, per DESIGN_SASHIKO_THREE_LAYER_PROMPTS:

- **Review procedures** (*.md): GLib/GNOME C conventions — naming, early
  exits over deep nesting, g_autoptr/g_autofree/g_steal_pointer ownership
  discipline, integer type preferences, GError rules, GObject
  introspection annotations, memory management; GJS rules — ES module
  imports, boxed/GObject handling from JS, no blocking main loop; meson
  build files; gettext/i18n conventions; documentation conventions.
- **Maintainer notes** (maintainers/): per-tenant notes seeded from each
  repository's contribution guidelines, CI configuration, and reviewer
  expectations; DOAP files name the humans.
- **Code notes** (notes/): generated per tenant tree by the existing
  notes engine (notes_corpus, code_notes). Multi-tenancy is what makes
  this per-repository rather than per-project: each tenant's tree gets
  its own notes corpus, so glib API knowledge does not bleed into a
  mutter review.

## 5. Ingestion, Delivery, and Feedback

- **Ingestion:** GitLab webhooks per tenant (project-level hooks on the
  pilot repositories; group-level hooks work once tenant routing exists,
  since only configured repositories are accepted). Signing tokens are
  per tenant per DESIGN_MULTI_TENANT_DAEMON.md §5. The pilot runs
  label-gated in opt-in mode (DESIGN_GITLAB_MR_DELIVERY.md §7): only
  merge requests carrying the review label are reviewed, so
  repositories adopt Sashiko at their own pace and any contributor can
  withdraw a merge request from review by removing the label.
- **Delivery:** merge-request notes and inline discussions per
  DESIGN_GITLAB_MR_DELIVERY.md; no email path.
- **Prior-version feedback:** merge-request threads across MR versions,
  via the GitLab feedback path in that document — GNOME's review history
  lives in MR discussions, so prior-round attribution works against the
  same versioned-merge-request model the versioned benchmark suite
  exercises.

## 6. Grounding Sources

- In-tree: CONTRIBUTING.md, HACKING.md, docs/, the meson build files, and
  each repository's CI configuration.
- API references for GLib, GObject, GJS, and Clutter/Meta (mutter) are
  in-tree (glib's gir and docs; mutter's docs) and within reach of the
  read-only git tools without any new infrastructure.
- CI observation (pipeline and job logs through the GitLab API) is a
  follow-up grounding tool named in DESIGN_RUNTIME_HARNESS.md §6; the
  profile's prompts should anticipate its output shape but not depend on
  it.

## 7. Benchmark Suite

A GNOME benchmark suite, built like the Linux ones from defects that
were actually fixed after merge:

- projects/gnome/benchmarks/benchmark_gnome_tiny.json first (9 entries
  for iteration), grown toward a standard suite.
- Candidates: merge requests that introduced a regression later fixed by
  a follow-up merge request, recoverable from gitlab.gnome.org history
  (the follow-up's description usually names what it repairs).
- Neutral clean entries (expect_clean) from merge requests that shipped
  without findings, to calibrate false positives — the
  benchmark_performance.json pattern.
- Each entry cites the public merge request, not internal database rows.

## 8. Rollout

1. ProjectId variant, workflow fork, prompt skeleton, and local review:
   sashiko review --project gnome run manually on real merge-request
   branches validates prompt quality with zero deployment.
2. Single-tenant daemon pilot on glib: webhooks in, summary notes out,
   the GitLab delivery doc's step 1.
3. mutter and gnome-shell tenants, inline discussions, prior-version
   feedback.
4. Benchmark suite growth and severity recalibration from pilot results;
   trusted bot accounts named and wired.

The runtime harness (DESIGN_RUNTIME_HARNESS.md) is deliberately not on
this critical path: the profile must stand up on static review first,
because the harness is the largest and riskiest of the three designs.
