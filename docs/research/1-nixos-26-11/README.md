# NixOS 26.11 upgrade

Research started: 2026-12-27.

- [findings.md](findings.md) -- the append-only evidence chain.
- [decisions.md](decisions.md) -- the auditable decision log.
- [roadmap.md](roadmap.md) -- the provisional order of implementation slices.

## Purpose

This doc owns one question: what must change for braid to be built, tested and
distributed against NixOS 26.11, and which upstream changes in that release
help or threaten braid as a product.

It covers btrfs-progs, the kernel, cryptsetup, NUT, systemd, util-linux,
ethtool, smartmontools, autosuspend, hddfancontrol and the NixOS modules braid
uses. It does not own the design of any new braid feature. A feature idea found
here gets its own decision or its own doc.

## Investigation rules

- Compare the exact revisions named in F1. Diff upstream source at the release
  tags rather than trusting release notes alone.
- Say whether a claim comes from a run, from reading source, or from a
  secondhand summary.
- Test the bump in a throwaway clone until a direction is selected.
- Keep the pin bump free of behavior changes, so a VM failure has one possible
  cause.

## Trigger and current evidence

At the start of the investigation, braid targeted NixOS 26.05. The five
fragile tools come from braid's pin, but systemd, util-linux, autosuspend,
hddfancontrol and the kernel come from the user's nixpkgs
([ADR 010](../../design/decisions/010-toolchain-pinning.md)). So a user who has
already moved to 26.11 can run a mix of versions. F19 covers that upgrade.

Summary of the evidence so far:

- Every check evaluates on 26.11 after small edits to test configs only (F2).
- No output format that braid parses was seen to change (F4).
- One repro test must be updated because btrfs-progs fixed the bug it locks
  (F5).
- All 193 checks pass on 26.11 with edits to test code only (F13, F15).
- The trial exposed a scrub repro failure (F14). All repros now pass on
  aarch64-darwin (F21). The native build and hotplug repros passed (F22).

## Current hypotheses

### H1 -- braid's CLI and NixOS module need no change for 26.11

Confirmed on aarch64 with the default kernel. Every check passes on 26.11 with
edits to test code only (F13, F15). The x86_64 hotplug repros also passed after a
test-only machine change (F22).

### H2 -- recaptured fixtures differ only in versions and run-specific values

Confirmed by F15. One contract test needs new expected numbers, because it holds
byte counts from the old capture.

### H3 -- systemd 262 keeps braid's lock and shutdown ordering

`systemctl` now starts and stops several units in one transaction (F8).
Confirmed: the lifecycle, lock and UPS shutdown VM tests pass (F13).

## Task ledger

### Phase 1 -- establish evidence

- DONE: Compare tool versions between the two pins (F1).
- DONE: Evaluate every check on 26.11 and find the smallest edit that makes
  them all evaluate (F2).
- DONE: Diff the upstream tools braid parses or depends on (F4 to F11).
- DONE: Run `just test-vm -k` on 26.11 with the F2 edits. 188 of 193 checks
  pass, and the five failures are in test code (F13).
- DONE: Rerun the six checks that F13 changes. All pass (F15).
- DONE: Run `just test-repro -k` on 26.11. 20 of 21 pass, and the failure is the
  expected scrub limit change (F14).
- DONE: Capture fixtures on 26.11 and review the diff (F15).
- DONE: Run the four x86_64-linux hotplug repros on real x86_64 Linux:
  `repro-kernel-journal-missing-disk-idle`,
  `repro-kernel-journal-missing-disk-io`, `repro-udev-missing-disk-idle` and
  `repro-udev-missing-disk-io`. They do not run on the aarch64-darwin builder,
  and CI does not run VM tests.

### Phase 2 -- choose a direction

- DONE: The user selected compatibility only (D1). Follow
  [the checklist](roadmap.md#a1-update-the-pin-and-tests) directly (D2).
- DONE: Check the scrub resume path (F16) and the RAID1 estimate in F6 (F17).
- DONE: Verify the host-first upgrade with an existing pool (F18, F19).
- DONE: Run the migration branch's stable suite on aarch64-darwin (F21).
- DONE: Build the package and verify the hotplug checks on native x86_64
  Linux (F22).

## Follow-ups outside the migration

- The hotplug repros use virtual disks. F22 covers QEMU device removal.
- Before pursuing rate limits, verify what happens to a preset limit when
  resume finds no work and braid starts a fresh scrub (F16).
- Does the new btrfs device-removal hook in kernel 7.4 fire for a disk under an
  open LUKS mapper (F7)?
- Statements about kernels 7.x marked "secondhand" in F7 came from a summary of
  release notes, not from source.

## Outcome

The compatibility work is complete. The stable pin, fixtures, tests and
installation guides now target 26.11. The host-first upgrade preserved the
pool and its contents (F19). The stable suite passed on ARM (F21), and the
native x86_64 package and hotplug tests passed with i440FX (F22).

D1 kept new features separate so failures could be traced to the upgrade.
Revisit scrub limits with evidence from the resume fallback (F16), UPS JSON
with real error fixtures (F10), and newer kernel behavior when the default
kernel changes (F7).
