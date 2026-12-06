# Design: Per-Project Runtime Harnesses

## 1. Overview & Motivation

Every tool the review agent has today is a pure, read-only function over
the git worktree: grep, read, blame, log, diff. Verification is adversarial
re-reading — verification shard stages that re-examine candidate findings
and demand cited evidence. The agent can ask questions about the code but
cannot interrogate it: it cannot compile, run, observe runtime state, or
look at what the code produces.

This was a deliberate kernel-era tradeoff, recorded as "the missing link"
in designs/DESIGN_LLM_REVIEW_STRATEGY.md §6A — kernel builds cost more
than the review, and untrusted patch code must not execute on the host.
The toolbox was nonetheless built open for it: designs/modular_llm_tools.md
names compiler_build and run_checkpatch as tools that should be addable by
registration alone.

This document specifies the general mechanism — project-declared sandboxed
runtime environments exposed to review stages as tools — and its first
instance: a gnome-shell harness with JavaScript evaluation and screenshot
capture. The GNOME deployment is the motivation: GNOME projects build in
minutes, and gnome-shell is an interactive runtime whose behavior (layout,
actors, animations, JS integration) is precisely what static review is
worst at judging.

## 2. What a Harness Is

The existing tools are stateless: same arguments, same answer, cacheable,
cheap to retry. A harness is a **session**:

```
prepare → (build, launch sandbox) → interact* → teardown
```

with resources (a container, CPU, memory), a wall-clock budget, and state
that survives between tool calls (a running shell, an accumulated log).
That difference drives everything in this design: session lifecycle,
tool scoping, budgeting, and the security model.

A harness is declared per project in Rust, consistent with the
stages-stay-in-Rust rule:

```
HarnessSpec {
    image: pinned container image (e.g. a GNOME runtime SDK),
    build:  commands run inside the sandbox against the review worktree,
    launch: how the runtime under test is started,
    interfaces: Eval / Logs / Screenshot endpoints for this runtime,
}
```

The gnome-shell instance, concretely: gnome-shell under cage with
mutter's headless backend, JavaScript evaluation through the
org.gnome.Shell.Eval D-Bus method (the same interface GNOME's own test
tooling uses), and screenshots through the shell's screenshot D-Bus API
or grim against the cage output. Building from the merge request under
review, not from a distro package, is the point: the harness tests the
patch.

## 3. Tool Surface

New tools, registered like any other and subject to the same output caps
as src/toolbox/command.rs enforces:

- harness_eval(code) — evaluate an expression or snippet in the runtime;
  for gnome-shell, JS via org.gnome.Shell.Eval.
- harness_screenshot() — capture the current frame; returns an image
  reference (see §5), optionally labeled.
- harness_logs(since) — runtime and build logs, capped.
- build is not a separate tool: prepare runs it, and its failure is a
  harness result (a build broken by the patch is a finding, not an
  infrastructure error).

Tool scoping follows the existing stage policy: ToolScope::Selected
names exactly which tools a stage sees, so harness tools are attached
only to designated experiment/verification stages. Analysis stages stay
read-only; the harness is never ambient capability.

Session semantics:

- One session per review, created lazily on the first harness tool call
  and shared through the tool context, alongside the worktree and
  virtual head.
- Ordering matters and results are not cacheable: an eval that errored is
  a result, not a transport failure, and is never blindly retried. Stage
  idempotency rules (retry the stage, not the call) apply.
- Teardown is guaranteed by the same supervision that bounds the review
  timeout: a review that dies mid-experiment leaves no container behind.

## 4. Sandbox and Threat Model

The code under review is untrusted, and this design executes it. The
boundary is a rootless container (podman) per review session:

- No network. The sandbox talks only to the daemon over a local socket
  for the eval/screenshot/log interfaces.
- Resource caps: CPU, memory, and process counts; wall-clock timeout per
  eval call and a total session budget.
- The review worktree is bind-mounted read-only; builds happen
  out-of-tree in sandbox scratch (meson's builddir-outside-srcdir is the
  GNOME-native shape). Nothing the sandbox writes persists the session.
- The image is operator-pinned configuration. A merge request can never
  change its own sandbox, its image, its caps, or its interfaces.
- Harness output is untrusted tool output like any other: size-capped,
  never executed, never parsed as instructions.

The untrusted-input-boundary review procedure (projects/sashiko/prompts/)
gains a harness section covering these rules, and the self-review checks
that harness code never constructs a container without the caps and
timeouts — the same one-constructor discipline the codebase already
applies to git process spawning.

## 5. Multimodal Prerequisite

Screenshots are only useful to a model that can see them. The AI layer
builds text-only requests today; provider APIs (Claude, Gemini) accept
image content blocks. The session runner's request building gains image
content support:

- harness_screenshot returns a reference; the prompt assembler inlines
  the image as a content block with a text caption at the point the
  stage cited it.
- Budgets are per stage, in images and bytes, mirroring the text
  budgets; a screenshot the model cannot cite is not sent.
- This seam is independent of the harness and has a second consumer:
  reading GTK and mutter reference-test image diffs, where the failure
  mode is a PNG pair that text logs describe poorly.

## 6. CI Observation (Related, Read-Only Sibling)

Not part of the harness, but named here because experiment stages want
both: a gitlab_ci tool fetching pipeline status and job logs for the
merge request under review, through the same per-tenant GitLab binding
and token as delivery (DESIGN_GITLAB_MR_DELIVERY.md). CI answers whether
something fails; the harness lets the agent reproduce and narrow it.
Timing: pipelines run concurrently with the review, so the tool either
polls briefly or the stage treats a pending pipeline as absent.

## 7. Cost and Scheduling

Harness sessions are the most expensive thing a review can do (container
start, build, runtime). Controls:

- A per-tenant harness concurrency cap, separate from review concurrency
  and the LLM quota.
- Build caching per tenant (a ccache volume or a prebuilt image keyed by
  tree state), so repeated reviews of successive MR versions do not
  rebuild the world.
- A no-silent-dependency rule: a finding may cite a harness result, but
  if the harness never ran (budget exhausted, unavailable), the stage
  output must record that the experiment did not happen — findings never
  implicitly rest on an experiment that was skipped.

## 8. Testing

- An in-process mock harness backend (fake Eval/Screenshot/Logs) for
  workflow and stage tests, so harness-dependent stages are testable
  without containers.
- Container tests, gated on podman availability, covering the caps:
  network denial, timeout teardown, read-only worktree enforcement.
- An end-to-end smoke harness using a trivial runtime (weston or cage
  with a stub client) rather than gnome-shell itself, so CI does not
  need the full GNOME stack.

## 9. Rollout

1. Multimodal image inputs (§5) — independent value: reftest diffs.
2. Harness framework with build and logs tools, proven on a simple C
   project (compile the MR, run the test suite).
3. The gnome-shell instance: eval and screenshots.
4. The CI observation tool (§6), which needs no sandbox at all.

## 10. Open Questions

- One persistent session across stages versus a fresh session per
  experiment stage: persistence is more powerful (state built up across
  evals) but couples stage retries to session state.
- Whether harness_eval transcripts enter prior-version feedback, so a
  later MR version's review knows what the previous round already
  probed.
- Container versus micro-VM isolation (e.g. kata) if a project's runtime
  needs a kernel boundary; the framework should treat the executor as
  swappable for exactly this reason.
