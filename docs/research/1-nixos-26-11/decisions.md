# Decisions

### D1 -- scope of the 26.11 bump

- Status: Selected on 2026-12-27. Native x86_64 verification pending.
- Evidence used: F2, F4, F5, F12, F13, F14, F15.
- Candidate solutions:
  - A. Bump only. Change the pin, test configs, fixtures, docs and the scrub
    limit repro. Take feature ideas later, one at a time.
  - B. Bump plus the product changes that the new versions allow, such as a
    bounded-rate scrub option and `upsc -j`.
- Tradeoffs and correctness risks: B ships the improvements sooner, but a VM
  failure could then come from braid or from upstream. A keeps one cause per
  change.
- Recommendation: A.
- Direction review: The user considered B and then chose A first.
- Selected direction: A. Revisit new features separately after the upgrade.
- Behavioral verification: The existing pool upgrade and Darwin suite passed
  (F19, F21). The x86_64 build and hotplug checks remain open (F20, F21).

### D2 -- track this migration directly in the roadmap

- Status: Selected on 2026-12-27.
- Evidence used: D1 fixes the scope. F12 through F15 identify the edits,
  failures and checks on the trial tree.
- Selected direction: The user approved a checklist in place of a separate
  plan for A1 through A3. This exception applies only to the 26.11 migration.
- Verification: Record results against the actual candidate as each item
  passes. Revisit scope if a failure requires a product behavior change.
