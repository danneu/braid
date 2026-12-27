# docs/research/ -- living research docs

A research doc is a scratchpad for one bounded investigation or strategy area.
It is not a plan or design decision. Ideas live here while they are discovered,
tested, refined, or rejected. Its roadmap turns the decisions it reaches into a
provisional order of plannable slices. Settled implementation work graduates to
a plan; durable architectural decisions graduate to project documentation.

This file is the index and operating contract. Table membership is the only
record of liveness: a doc is live iff its row is in `## Live`. Closing a doc
moves its row to `## Closed`. Numbers are never reused or renumbered.

## Starting a research doc

When asked to "start a research doc for TOPIC":

1. Read this file and scan both tables for overlapping or prior research.
2. Choose the next unused integer `N` and a short kebab-case topic slug.
3. Create `docs/research/N-topic/README.md`, `findings.md`, `decisions.md`,
   and `roadmap.md` from the templates below.
4. Add one row to `## Live`, in ascending numeric order. Keep `Owns` and `Next`
   to one clause each.
5. Bound the trigger, initial hypotheses, and first evidence-producing tasks.
   Do not begin implementation unless research reaches an explicit decision
   gate that authorizes it.

If the topic continues a closed doc, use a new number. Link the ancestor from
the new doc and the successor from the old doc. Do not reopen the old doc.

## Live

| # | Doc | Owns | Next |
| --- | --- | --- | --- |
| 1 | [1-nixos-26-11](1-nixos-26-11/README.md) | Moving braid from NixOS 26.05 to 26.11, and what its upstream changes mean for braid | Verify [A2](1-nixos-26-11/roadmap.md#a2-verify-existing-pools-and-linux-builds) on native x86_64 Linux |

## Closed

| # | Doc | Owns | Result |
| --- | --- | --- | --- |

Closed results start with `Shipped`, `No change`, `Rejected`, `Declined`,
`Superseded`, or `Tooling`.

## Contract

- A doc owns one bounded question and starts as a folder with `README.md`,
  `findings.md`, `decisions.md`, and `roadmap.md`. A doc that predates
  `roadmap.md` gets one the next time its work produces or changes a decision.
- Its `README.md` is the orientation and handoff layer: purpose, rules, trigger,
  hypotheses, task ledger, rejected ideas, open questions, and outcome.
- Its `roadmap.md` is provisional and directional: the ordered implementation
  slices its decisions imply, as markdown checkboxes. The task ledger owns
  research work (evidence, experiments, gates); the roadmap owns the work that
  graduates into plans. Listing a slice decides nothing. See the roadmap
  template for its rules.
- Promote large findings, reproduction recipes, artifacts, or other growing
  material to linked files in the same folder. Unlinked support files do not
  belong to the research record.
- Keep the task ledger current. Use `TODO`, `RESEARCH`, `VETTING`, `ACTIVE`,
  `DONE`, or `REJECTED`. An `ACTIVE` task records what ran, what happened, and
  the next concrete step.
- Give hypotheses stable IDs (`H1`, `H2`, ...), findings stable IDs (`F1`,
  `F2`, ...), and decisions stable IDs (`D1`, `D2`, ...).
- Prefer grouping new experiment artifacts by ledger chronology and finding:
  `experiments/phase-N-fK-short-name/` when the ledger has phases, or
  `experiments/fK-short-name/` otherwise. This makes succession and ownership
  visible in a directory listing. If one finding needs multiple ordered
  experiments, prefix their names with `01-`, `02-`, and so on. Keep historical
  paths stable unless moving them is itself part of the task, and make test and
  typecheck commands recurse into experiment subdirectories.
- Separate observations from inferences. Record competing explanations,
  uncertainty, provenance, commands or inputs, and the next action.
- Never silently replace evidence or remove rejected ideas. Append new evidence,
  mark superseded interpretations, and preserve rejection reasons.
- Audit observable behavior and invariants before implementation. Do not demand
  tests coupled to helpers, branches, or private structure.
- Update the doc as work proceeds. A fresh agent must be able to continue using
  only the repository and the doc.
- Close only when its questions have answers and nothing is waiting on anyone.
  Every roadmap slice is checked off, moved to a successor doc, or struck with
  a reason. Record what was learned, what graduated elsewhere, what was
  rejected, and what evidence would justify follow-up research.

## Main README template

```markdown
# Research topic

Research started: YYYY-MM-DD.
Continues: [N-topic/README.md](../N-topic/README.md) (`N/F3`). <!-- if needed -->

- [findings.md](findings.md) -- the append-only evidence chain.
- [decisions.md](decisions.md) -- the auditable decision log.
- [roadmap.md](roadmap.md) -- the provisional order of implementation slices.

## Purpose

What this doc owns, why it exists, and the boundary it must preserve.

## Investigation rules

- Investigation-specific evidence, comparison, testing, and implementation constraints.

## Trigger and current evidence

The observation that opened the investigation, with provenance and caveats.

## Current hypotheses

### H1 -- falsifiable explanation

Supporting evidence, competing explanations, and what confirms or rejects it.

## Candidate direction, pending evidence

The promising shape and why. Omit until evidence supports a candidate.

## Task ledger

### Phase 1 -- establish evidence

- TODO: Concrete action whose result will be recorded in F1.
- RESEARCH: Decision gate with explicit acceptance or rejection criteria.

## Rejected

### Rejected idea

Why it was considered, evidence against it, and the reopening condition.

## Open questions and caveats

- Unresolved facts, provenance limits, and live constraints.

## Outcome

Investigation in progress.
```

## Findings template

```markdown
# Findings

### F1 -- stable descriptive name

- Status:
- Date and investigator:
- Commit and worktree state:
- Commands, inputs, or reproduction:
- Result or artifact paths:
- Measurements or examples:
- Observation:
- Inference:
- Competing interpretations:
- Uncertainty:
- Next action:
```

Omit fields that do not apply, but keep observations, inferences, and decisions
distinct. Profiled timings are diagnostic unless produced by a controlled
benchmark. Performance claims name the benchmark, commit, environment, and
compatibility conditions.

## Decisions template

```markdown
# Decisions

### D1 -- decision being made

- Status:
- Evidence used:
- Candidate solutions:
- Tradeoffs and correctness risks:
- Recommendation:
- Direction review:
- Selected direction:
- Behavioral verification:
- Quantitative verification, when applicable:
- Decision and rationale:
```

Keep recommendation, direction approval, implementation, and verification as
separate states. A controlled experiment can validate a cause without becoming
production code.

## Roadmap template

```markdown
# Roadmap: outcome, one slice at a time

Provisional. A rough ordering of the slices that take the tree from "today's
state" to "the outcome this doc's decisions select", each small enough to
plan, review and land alone. The task ledger in [README.md](README.md) is the
master list for research; nothing here is decided by being listed.

How to use this file:

- Check a slice off when its plan is promoted and its commits have landed.
  Add the plan citation next to it, and the measured result when the slice
  exists to move a number.
- Edit freely. Reorder, split, merge, add or delete slices as evidence
  arrives; note why in one line when the change is not obvious. Strike a
  dropped slice (`- [ ] ~~B3. ...~~ Dropped: reason.`) rather than deleting
  it. Keep numbering stable within a group so conversations can cite
  `roadmap B2`.
- A numbered slice goes through plan, review, revise, then impl. Letters
  group; the ordering principle below sets the order.
- Every slice names what is observable afterwards: a behavior, a test, or a
  measurement. A slice with no observable outcome is not a slice.
- Every slice cites the decision that scopes it and the finding that
  justifies it. A slice whose decision is still open says so
  (`Gated on D4.`) and is not planned until the decision is selected.

Ordering principle: why the groups go in this order, in a few sentences.

## A. Group name (D1, F2)

- [ ] A1. What changes, in a sentence or two. Observable: the behavior,
  test, or measurement that shows it landed.
- [ ] A2. Next slice. Gated on D2.

## Unscoped

- [ ] Candidate work a finding suggests but no decision covers yet.
```

Until the doc has a selected decision, `roadmap.md` holds the header, the
"How to use" rules, and one line under `## Unscoped` naming the gate it waits
on.

## Investigation flow

Use the task ledger as an evidence funnel:

1. Establish a trustworthy baseline or reproduction.
2. Attribute the behavior to a cause with falsifiable hypotheses.
3. Compare credible directions against the evidence.
4. Pause at an explicit direction gate when the choice matters.
5. When a direction is selected, add or revise the roadmap slices it implies.
6. Implement and verify only the selected direction, one roadmap slice at a
   time.
7. Close with a clean behavioral or quantitative result.

When continuing a doc, cite the inherited `N/F#` or `N/D#` boundary and start
the new doc's IDs at `F1` and `D1`. Outside this directory, use
`research/N/F#` and `research/N/D#` so the index is unambiguous, and
`research/N roadmap B2` for a roadmap slice.

Before working in an area with a live research doc, read its task ledger and
roadmap first, then the findings, decisions, hypotheses, and caveats referenced
by the active task or slice. Before proposing an idea, check rejected ideas and
competing interpretations.
