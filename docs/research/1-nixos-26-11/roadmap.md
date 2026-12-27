# Roadmap: braid on NixOS 26.11, one slice at a time

Provisional. A rough ordering of the slices that take the tree from "pinned to
26.05" to "the outcome this doc's decisions select", each small enough to plan,
review and land alone. The task ledger in [README.md](README.md) is the master
list for research; nothing here is decided by being listed.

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

## Unscoped

- [ ] All slices wait on D1. Candidates that no decision covers yet: a
  bounded-rate scrub option (F5), `upsc -j` in place of text parsing (F10), a
  recovery hint for the new btrfs mount refusal (F6), and a suspend-during-replace
  repro on an opt-in 7.x kernel (F7).
