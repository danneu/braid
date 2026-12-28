# NixOS 26.11 compatibility checklist

[D1 and D2](decisions.md) cover A1 through A3. Work directly from this list.
Check each item when its stated outcome holds on the migration branch. Add
the commit or command result beside it. Leave blocked items open and record
what prevented verification. [Trial results](findings.md) guide the work.

## A1. Update the pin and tests

- [x] Change `flake.nix` to `nixos-26.11` and run `nix flake update nixpkgs`.
  Confirm only the nixpkgs node changed in `flake.lock`. Compare the revision
  and tool versions with F1 and record any drift before relying on the trial. Only
  nixpkgs changed. Its revision matches F1.
- [x] Apply the initrd and journald changes in F2. Set the eval harness's
  fresh-system baseline to 26.11 (F12). Force evaluation of every check's
  `drvPath` and resolve any remaining option errors. All 193 Darwin derivations
  evaluated.
- [x] Fix the VM copy calls and autosuspend config lookup. Force `drvPath`
  in both scrub option tests so the rejected and accepted configurations
  exercise NixOS assertions. Rerun the six checks named in F13 with
  `just test-vm` and confirm the migration message still appears. All six passed
  on aarch64-darwin.
- [x] Move the stable fixture directory, golden test target, loaders and capture
  recipes together (F12). Preserve the manual SMART fixtures and WoL cases.
  Run `just capture-all-fixtures` and review the diff against F4 and F15. Capture
  passed. The new outputs use both mapper names and updated progress values. SMART
  files are unchanged.
- [x] Reconcile the running scrub assertion with the new capture (F15).
  Run `just test-rust` including the serial state-mode tests, then
  `just test-parsers`. Confirm both pass and investigate any format change. Both
  passed (F21).
- [x] Update the scrub repro and shared helper notes (F5, F14). Verify an
  explicit rate holds on every device and previous limits return after the
  run. Avoid relying on catching an unlimited scrub mid-run. Run
  `just test-repro repro-btrfs-scrub-limit-bounds-rate` and confirm it passes.
  Passed with a distinct preset and launch rate.
- [x] Run `just fetch-references`. Recheck versioned citations and update
  parser and testing guidance for the new stable lane (F12). Fetch succeeded and
  source citations were checked against the new tags.
- [x] Run `just clippy` and `just test-all` on the resulting tree. Record the
  platform, warnings and results for both checks and repros (F11, F13–F15). Passed
  on aarch64-darwin with the three warnings in F11 (F21).

## A2. Verify existing pools and Linux builds

- [x] Create a disposable RAID1 pool on 26.05. Record membership and file
  checksums. Upgrade the host first, then braid, keeping disks, braid state
  and the installed system's state version. At each boot verify tool versions,
  unlock, status, checksums and lock against the baseline (F18). All three boots
  passed (F19).
- [x] Build the x86_64 Linux package and run the four hotplug repros in the
  [task ledger](README.md#task-ledger). The native build passed. Both journal
  and both udev checks passed on i440FX (F22).

## A3. Verify distribution and documentation

- [x] Update README, install, getting started and NixOS configuration examples,
  including the Home Manager branch. Review the ADRs and internals listed in
  F12. Preserve historical claims and existing installations' state versions.
  Verified the Home Manager branch with `git ls-remote`.
- [x] Evaluate the documented no-follows example on x86_64 Linux. Compare
  `config.braid.package.drvPath` with the release flake's
  `packages.x86_64-linux.braid-cli-unwrapped.drvPath` and confirm they match
  (F1, F18). Run `just docs-build` and `just check-doc-links` (F12). Both checks
  passed and the derivations matched (F20).

## Outside this release

- [ ] Revisit scrub rate limits (F5, F16) once the pinned btrfs-progs includes
  a fix for [#1260](https://github.com/kdave/btrfs-progs/issues/1260).
  Update `tests/repro/btrfs-scrub-limit-bounds-rate.py` to verify that
  `scrub resume` leaves each device's limit intact when it exits 2.

Track UPS JSON (F10), a mount refusal hint (F6) and opt-in kernel experiments
(F7) separately. None blocks D1.
