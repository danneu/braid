# Decisions

### D1 -- scope of the 26.11 bump

- Status: Open. Waiting on the user's selection.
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
- Direction review: Pending.
- Selected direction: None yet.
