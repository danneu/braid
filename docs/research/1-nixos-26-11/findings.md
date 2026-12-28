# Findings

All findings are dated 2026-12-27 and were made at braid commit `1b5edd78`
with a clean worktree, unless an entry says otherwise. "Old pin" is nixpkgs
`b51242d7d43689db2f3be91bd05d5b24fbb469c4` (braid's 26.05 lock). "New pin" is
nixpkgs `6aa7b2cef3e53e8098d6f01a7dc8f54b350f4957` (the head of `nixos-26.11`
that day).

### F1 -- what the release changes

- Status: Confirmed by evaluating both pins for x86_64-linux.
- Measurements or examples:

| Tool | Old pin | New pin | Comes from |
| --- | --- | --- | --- |
| btrfs-progs | 6.19.1 | 7.3 | braid's pin |
| cryptsetup | 2.8.6 | 2.8.8 | braid's pin |
| NUT | 2.8.4 | 2.8.5 | braid's pin |
| smartmontools | 7.5 | 7.5 | braid's pin |
| ethtool | 7.0 | 7.2 | braid's pin |
| systemd | 260.1 | 262.2 | user's nixpkgs |
| util-linux | 2.42 | 2.42.4 | user's nixpkgs |
| default kernel | 6.18.33 | 6.18.71 | user's nixpkgs |
| `linux_latest` | 7.0.10 | 7.4 | user's nixpkgs |
| autosuspend | 10.1.0 | 11.3.0 | user's nixpkgs |
| hddfancontrol | 2.1.1 | 2.1.2 | user's nixpkgs |
| samba | 4.23.8 | 4.25.1 | user's nixpkgs |
| rustc | 1.95.0 | 1.99.1 | braid's build |

- Observation: The default kernel stays in the 6.18 series. The new pin also
  packages 6.1, 6.6, 6.12, 7.3 and 7.4.
- Inference: Kernel features newer than 6.18 reach only users who choose a newer
  kernel.

### F2 -- only test configs stop evaluating

- Status: Confirmed by evaluation.
- Commands, inputs, or reproduction: Evaluate `drvPath` of every
  `checks.aarch64-darwin` attribute with the `nixpkgs` input moved to the new
  pin.
- Observation: Unmodified, 45 of 193 checks fail to evaluate. With the edits
  below, all 193 evaluate. Neither removed option is used in `modules/`.
  - `boot.initrd.systemd.enable` no longer has any effect, because the scripted
    initrd is gone. Delete it from `tests/module/lib/initrd-fixture.nix`.
  - `services.journald.extraConfig` was replaced. Change
    `extraConfig = "Storage=persistent"` to
    `settings.Journal.Storage = "persistent"` in
    `tests/module/systemd-lifecycle.nix`, `tests/module/ups-early-shutdown.nix`,
    `tests/module/ups-lb-clean-shutdown.nix`,
    `tests/module/ups-lb-during-balanced-add.nix`,
    `tests/module/ups-lb-during-remove-missing.nix`,
    `tests/module/ups-lb-during-remove.nix` and
    `tests/module/ups-lb-during-replace.nix`.
- Uncertainty: Evaluation shows that the options exist. It does not show that
  the systems behave the same; F3 covers that.

### F3 -- the VM and repro suites on 26.11

- Status: Answered by F13 (VM suite) and F14 (repro suite).
- Commands, inputs, or reproduction: `just test-vm -k` and `just test-repro -k`
  in a throwaway clone with the F2 edits, on the aarch64-darwin Linux builder.
- Next action: Append a new finding with the results.

### F4 -- no parsed output format was seen to change

- Status: Confirmed by reading source, then by captured fixtures (F15).
- Commands, inputs, or reproduction: `git diff` between the upstream release
  tags for each tool.
- Observation:
  - btrfs-progs: the output code for scrub status, balance, device stats, device
    usage, filesystem usage, filesystem show, filesystem df and subvolume list
    changed how it calls its print helper, not what it prints.
  - btrfs-progs: `balance` now warns when a filter is given twice, or when
    `soft` has an argument. braid passes `-dconvert=raid1,soft` and
    `-mconvert=raid1,soft`, which trigger neither.
  - btrfs-progs: the scrub error text changed to "there are N device(s) with
    uncorrectable errors". The exit code is still 3, and braid relies on the
    exit code.
  - cryptsetup: the diffs of `src/cryptsetup.c` and
    `lib/luks2/luks2_json_metadata.c` contain no `luksDump` output change.
  - NUT: plain `upsc` output still prints one `key: value` pair per line.
  - ethtool: `common.c`, which prints the `Wake-on:` lines, is identical in 7.0
    and 7.2.
  - smartmontools: same version, so its hand-made fixtures need no refresh.
- Next action: `just capture-all-fixtures`, then `just test-rust`, then
  `just test-parsers`, as
  [parser compatibility](../../dev/parser-compatibility.md) requires.

### F5 -- btrfs-progs fixed the scrub limit, which breaks one repro test

- Status: Confirmed by reading source, then by a run (F14). F14 corrects the
  value predicted below for the failing subtest.
- Commands, inputs, or reproduction: btrfs-progs `cmds/scrub.c`, function
  `scrub_start`, v6.19.1 against v7.3.
- Observation:
  - `scrub_start` saves each device's limit, then writes its own `--limit` value
    to every device. Without the flag it writes 0, which means unlimited. This
    is the same in both versions.
  - In 6.19.1 it restores each saved limit just before it waits for that device.
    In 7.3 it restores all of them after every device has finished.
  - braid runs `scrub start -B` with no `--limit`
    (`cli/src/cmd.rs#CmdRequest::BtrfsScrubStart`).
- Inference:
  - `scrub start --limit RATE` now holds the rate on every device for the whole
    run, with no need to set `scrub limit` first.
  - A plain `scrub start` now ignores a rate set earlier with
    `btrfs scrub limit` on every device. In 6.19.1 the first device still got
    its limit back at once. So a user who set a limit by hand loses the little
    effect it had on braid's scrubs.
  - The last subtest of `tests/repro/btrfs-scrub-limit-bounds-rate.py` expects
    the old pattern, the configured rate on the first device and 0 on the
    second. It should now read 0 on both, so the subtest must be rewritten.
  - The shared launcher in `tests/repro/scrub_throttle_helpers.py` stays correct
    and must keep passing `--limit`.
- Next action: Update the repro test and the helper's explanation with the bump.
  Treat a bounded-rate scrub option as a separate decision.

### F6 -- kernel 6.18 fixes help braid, but do not need the bump

F17 supersedes the interpretation of the RAID1 space estimate below.

- Status: Confirmed by reading the stable kernel history from 6.18.33 to
  6.18.71.
- Measurements or examples:

| Stable commit | First release | What it fixes |
| --- | --- | --- |
| `9309940864` | 6.18.66 | Cancelling a scrub that is just finishing could hang. braid cancels scrubs on lock, suspend and shutdown. |
| `b896e742df`, `50cc212741` | 6.18.65 | Free-space estimates for RAID1 on unequal disks were too high, which could force the pool read-only. |
| `4cdf5d4b5c` | 6.18.67 | Removing a missing device left a sysfs entry that pointed at freed memory. This is the `remove-missing` path. |
| `b6711a77ae` | 6.18.53 | Scrub errors named the wrong file, because the log gave the start of the 64 KiB stripe. |
| `7a64521802` | 6.18.39 | `fstrim` could crash the kernel on a degraded pool whose missing disk came back. |
| `8ced1d242c` | 6.18.42 | An extra copy of the LUKS volume key stayed in kernel memory from `luksOpen` until `luksClose`. |

- Observation: The `nixos-26.05` channel head on the same day (nixpkgs
  `90465a9eff07498f9617c2a97f2a048a421ea0e7`) also ships 6.18.71.
- Inference: Users get these fixes by updating their system on either release.
  They are not a reason to move to 26.11. braid's VM tests do gain them, because
  the old pin tests against 6.18.33.
- Observation: `fb2b589520` adds a mount check that refuses a pool when a
  registered device is not part of it. The error tells the user to run
  `btrfs device scan --forget`. `c3b02618fe` stops that check from refusing a
  pool with a running replace. Both first shipped in 6.18.65.
- Inference: No 6.18 release has the check without its correction. braid could
  still explain this new refusal to the user.

### F7 -- newer kernels change replace and missing-disk behavior

- Status: Mixed. Each line names its source.
- Observation:
  - From kernel 6.19, suspend cancels a running scrub or replace instead of
    waiting for it, and the replace must start again from the beginning.
    Secondhand, but it matches the note in
    [btrfs dev_replace resume](../../internals/btrfs/dev-replace-resume.md#path-b-v619-freezesignal-cancellation).
  - The nixpkgs btrfs scrub unit drops its `sleep.target` conflict only when the
    kernel is 6.19 or newer. Read from the new pin.
  - Kernel 7.4 has a btrfs hook for a removed block device. It marks the device
    missing and either continues degraded or, if it cannot stay writable,
    returns an error. 6.18.71 has no such hook. Read from `fs/btrfs/super.c`,
    function `btrfs_remove_bdev`.
  - The `exclusive_operation` strings that braid parses are the same in 7.4 as
    the ones listed in `cli/src/preflight.rs`. Read from `fs/btrfs/sysfs.c`.
  - The choice of RAID1 read policy is still limited to experimental builds in
    7.4. Read from `fs/btrfs/sysfs.c`.
- Inference:
  - braid must keep its sleep inhibitor and its scrub conflict with
    `sleep.target` while 6.18 is the default kernel.
  - The removal hook could change the states in
    [device disappearance](../../internals/tool-behavior/device-disappearance.md).
    It may not fire for braid, because btrfs sits on a LUKS mapper that stays
    open after the disk is gone.
- Uncertainty: Nobody has run braid on 7.3 or 7.4.
- Next action: The replace note asks for a sibling repro once such a kernel
  reaches stable NixOS. It has, but only as an opt-in kernel.

### F8 -- systemd 262 shows no break, but touches ordering

- Status: Supported by reading the systemd 261 and 262 release notes against
  `modules/braid/`. VM tests must confirm it.
- Observation:
  - `systemctl` starts or stops several units as one transaction instead of one
    call per unit.
  - tmpfiles rejects an argument on line types that do not use one. The rules in
    `modules/braid/storage.nix` pass none.
  - Start rate limits count time spent suspended. braid turns the limit off on
    its main units.
  - A new minimum uptime, 15 seconds by default, delays a shutdown requested
    very early in boot. VM tests that shut down right after boot may take
    longer.
- Next action: Read the lock, lifecycle and UPS shutdown results first (H3).

### F9 -- the other host-provided tools already fit

- Status: Supported by reading source and the NixOS modules.
- Observation:
  - autosuspend 11 moved `--config` after the `daemon` subcommand. The 26.11
    NixOS module already does this, and braid uses that module. A failing check
    still counts as activity, so an error keeps the NAS awake.
  - hddfancontrol 2.1.2 accepts up to five failed probes in a row before it
    exits. In 2.1.1 one failure stopped it, and braid's unit restarted it. During
    those retries it treats the drive as asleep.
  - `services.btrfs.autoScrub` now uses template units. braid's guard reads only
    `services.btrfs.autoScrub.enable`, so it still works.
  - The VM test driver now warns when a timeout is a bare number.

### F10 -- cryptsetup and NUT fixes worth having

- Status: Supported by reading release notes and source.
- Observation:
  - cryptsetup 2.8.8 reads a header backup through one open device during
    restore, so the file cannot be swapped between the check and the write. It
    also validates key lengths and handles volume keys in the keyring more
    safely. Upstream tells all users to upgrade.
  - NUT 2.8.5 waits longer before it calls UPS data stale, sends the forced
    shutdown notice on the primary, and keeps talking to the server while a
    shutdown is in progress.
  - NUT 2.8.5 adds `upsc -j`, which prints JSON.
- Inference: `upsc -j` could replace the text splitting in
  `cli/src/parse/upsc.rs#parse_upsc`. The typed fields and their rules would
  stay.
- Next action: Capture real `upsc -j` output, including the error cases, before
  proposing the change.

### F11 -- Rust 1.99 adds three lint warnings

- Status: Confirmed. Clippy exits 0 on aarch64-darwin with the new pin.
- Observation: The warnings are in `cli/src/doctor.rs` (a `match` that can be
  `?`), `cli/src/confirm.rs` (a byte string) and `cli/src/discover.rs` (an extra
  reference in `assert!`).
- Uncertainty: Code compiled only on Linux was not linted.

### F12 -- what the bump must touch in the repo

- Status: Confirmed by searching for `26.05`, `26_05` and version-stamped
  citations. Commit `9d237f7b` made the last such bump and is the template.
- Observation:
  - Pin: `flake.nix` and `flake.lock`.
  - Test configs: the files in F2, plus `stateVersion` in
    `tests/eval/_braid-eval-harness.nix`.
  - Fixture lane: `cli/tests/fixtures/nixos-26.05/`,
    `cli/tests/golden_nixos_26_05.rs`, the paths in `cli/src/ups.rs` and
    `cli/src/test_fixtures/`, the contract tests in `cli/src/parse/`, and the
    capture recipes in `justfile`.
  - Repro test: the scrub limit test in F5.
  - User docs: `README.md` and the getting started, install and NixOS
    configuration guides, including the home-manager release.
  - ADRs 010, 020, 024, 027 and 029, and the pages under `docs/dev/` and
    `docs/internals/` that name the release or btrfs-progs 6.19.1.
  - Citations of upstream source by version: run `just fetch-references`, then
    check each one again.

### F13 -- the first full VM run on 26.11: 188 of 193 pass

- Status: Confirmed by a run. The fixes below pass (F15).
- Commands, inputs, or reproduction: `just test-vm -k` in a throwaway clone with
  the F2 edits, on aarch64-darwin. Answers the VM half of F3.
- Observation: Five checks fail. All five failures are in test code.
  - `capture-tool-fixtures`, `capture-ups-fixtures` and `progress-monitoring`
    never start. The test driver now fails its type check on a deprecated call.
    Rename `copy_from_vm` to `copy_from_machine` in the three `.py` files.
  - `braid-auto-suspend` looks for the config path after `-c`. The new
    autosuspend module passes `--config`. This corrects F9, which said only that
    braid's module still fits.
  - `eval-auto-scrub-removed-options` reports that a config with a retired option
    still builds. It does not. NixOS moved its assertion check from
    `system.build.toplevel` itself to that value's `drvPath`, and the test
    stops at the first. Evaluating `drvPath` on 26.11 fails with braid's full
    migration message.
- Observation: `tests/eval/auto-scrub-interval-warnings.nix` passes, but one of
  its claims no longer tests anything. It uses the same pattern to show that a
  warned config still builds, and that now succeeds for a broken config too. Use
  `drvPath` there as well.
- Observation: `copy_from_machine` already exists in the old pin.
- Inference: These test fixes should also work on 26.05, so they could land
  before the bump. That has not been run.
- Inference: The lifecycle, lock and UPS shutdown tests pass on systemd 262 and
  NUT 2.8.5, which supports H3.
- Uncertainty: `progress-monitoring` and most of `braid-auto-suspend` have not
  run on 26.11 yet, so H1 is not settled.
- Next action: Rerun the six affected checks with the fixes.

### F14 -- the repro suite on 26.11: 20 of 21 pass, and F5 is confirmed

- Status: Confirmed by a run. Answers the repro half of F3.
- Commands, inputs, or reproduction: `just test-repro -k` in a throwaway clone
  with the F2 edits, on aarch64-darwin. The four x86_64-linux hotplug repros are
  not part of this set.
- Observation: Only `repro-btrfs-scrub-limit-bounds-rate` fails, in the subtest
  that F5 named.
- Measurements or examples: Both scrubs read the same 400 MiB payload per
  device, with `btrfs scrub limit` set to 20 MiB/s on both devices first.

| Launch | Duration | Source of the time |
| --- | --- | --- |
| `scrub start --limit 20m` | 20.4 s | the test's own wall time |
| `scrub start` | 0.14 s | kernel log, start to finish |

- Inference: On btrfs-progs 7.3 a plain `scrub start` ignores a preset limit on
  every device, as F5 says.
- Observation: The failing assertion read the configured rate on both devices,
  not the 0 on both that F5 predicted. The unlimited scrub had already finished
  and put the limits back before the next sample.
- Inference: The new subtest should not sample the limit during the scrub,
  because the scrub is too short to catch. It should assert that a plain scrub
  finishes well under the time the preset rate would need.
- Observation: The repro tests for an interrupted replace, a degraded pool,
  ENOSPC and the kernel journal hints all pass.

### F15 -- all 193 checks pass, and the new fixtures parse

- Status: Confirmed by runs in a throwaway clone on aarch64-darwin. Closes the
  open points in F4 and F13.
- Commands, inputs, or reproduction: `just test-vm -k` for the six checks that
  F13 changes. Then copy the fixtures from the `capture-tool-fixtures`,
  `capture-ups-fixtures` and `progress-monitoring` outputs over
  `cli/tests/fixtures/nixos-26.05/`, and run `cargo test --no-fail-fast`.
- Observation: All six checks pass. With the 188 from F13, each of the 193
  checks has passed on 26.11. No file under `cli/src/` or `modules/` changed.
- Observation: The fixture diff holds only UUIDs, dates, sizes, key derivation
  costs, salts, progress numbers, NUT's version and driver state, and one path
  spelling. `btrfs device usage` and `btrfs filesystem usage` name the second
  disk `/dev/dm-1`, where the old capture has `/dev/mapper/braid-vdc`. The first
  disk was already `/dev/dm-0` in the old capture.
- Inference: The path spelling is probably capture timing, not a format change,
  because the old capture mixes both forms.
- Observation: All 35 golden tests pass. One contract test fails:
  `cli/src/parse/btrfs_scrub_status.rs#scrub_parses_nixos_26_05_running` holds
  byte counts copied from the old capture. The parser read the new counts
  correctly.
- Next action: Update those counts when the fixtures are recaptured.
- Uncertainty: `just test-state-modes` was not run. Nothing here covers
  x86_64-linux.

### F16 -- resume accepts a limit but can skip restoring it

- Status: Source review at braid `802467c5`. No runtime test of this path.
- Observation: In [btrfs-progs 7.3, cmds/scrub.c](https://github.com/kdave/btrfs-progs/blob/v7.3/cmds/scrub.c),
  `cmd_scrub_resume` calls `scrub_start` with resume enabled. The shared parser
  accepts `--limit` even though the resume help omits it. It writes the requested
  rate or zero to each device before checking for unfinished work. When there
  is none, it jumps past the restore loop and returns 2. The old pin has the
  same early exit.
- Inference: On successful writes, a preset limit can already be lost before
  `cli/src/scrub_resume_or_start.rs#cmd_scrub_resume_or_start` falls back to a
  fresh start. F14 tested direct starts. It did not test this sequence.
- Next action: For any future rate option, check each device before and after
  both a real resume and the exit-2 fallback. This predates the upgrade.

### F17 -- the default kernel still uses aggregate space for overcommit

- Status: Source review at braid `802467c5`. Corrects F6.
- Observation: Linux 6.18.71 [volumes.c](https://github.com/gregkh/linux/blob/v6.18.71/fs/btrfs/volumes.c)
  updates per-profile estimates in `btrfs_update_per_profile_avail`. In
  [space-info.c](https://github.com/gregkh/linux/blob/v6.18.71/fs/btrfs/space-info.c),
  `btrfs_can_overcommit` calls `calc_available_free_space`, which still divides
  aggregate free chunk space by the profile factor. Separately,
  `cli/src/status.rs#get_capacity` takes free bytes from the btrfs-progs
  `Free (estimated)` field.
- Inference: The two backports in F6 do not establish a fix for metadata
  overcommit on unequal disks or a change to the free space braid reports.

### F18 -- a host upgrade can leave braid on its old tools

- Status: Evaluation only at braid `1b5edd78`, using F1's pins.
- Reproduction: Evaluate the new pin's `lib.nixosSystem` for x86_64-linux
  with the old flake's `nixosModules.default`, braid enabled, no input
  override, an ext4 root and `system.stateVersion` kept at 26.05.
- Observation: The system derivation evaluated with kernel 6.18.71, systemd
  262.2 and btrfs-progs 6.19.1. F15 tested the new pin throughout.
- Next action: Create a disposable RAID1 pool on the old system. Preserve its
  disks and braid state across the host upgrade and then the braid upgrade.
  Verify membership, file checksums, lock and unlock at each step.

### F19 -- the existing mirror survived both upgrade steps

- Status: Passed on aarch64-darwin, migration worktree based on `802467c5`.
- Reproduction: Run three NixOS test drivers with `--keep-machine-state`
  in one build directory. Keep the same machine name, root disk, two virtio
  data disks, and `system.stateVersion` of 26.05. Use the default module
  with the corresponding aarch64 Linux CLI from the bootstrap test because
  the public Linux package targets x86_64.
- Observation: On the old pin and braid `1b5edd78`, create a RAID1 pool with
  `braid add`. Write a random file and save its SHA-256 digest and that of
  `/var/lib/braid/pool.json` on the root disk. Lock the pool. On every boot,
  unlock, check status, verify both digests and the RAID1 data profile, lock
  and check that the mount is gone. All three passed.

| Host and braid | Kernel | systemd | btrfs-progs |
| --- | --- | --- | --- |
| Old host and old braid | 6.18.33 | 260.1 | 6.19.1 |
| New host and old braid | 6.18.71 | 262.2 | 6.19.1 |
| New host and new braid | 6.18.71 | 262.2 | 7.3 |

### F20 -- translated x86_64 builds change missing-program errors

- Status: Observed on the Mac's Linux builder with the F1 new pin.
- Observation: The default x86_64 module selected the same CLI derivation as
  the release package. Building the wrapper failed in
  `cli/src/cmd.rs#real_runner_missing_program_hint_follows_exec_path_rule`.
  The absolute missing executable returned status 127.
- Reproduction: Compile a standalone Rust program for each Linux architecture
  on the same builder. Run `std::process::Command::new(path).arg("arg").output()`
  with the bare and absolute names from the test. Native ARM returned
  `NotFound` for both. The translated x86_64 environment reported VirtualApple
  and returned a child exit status of 127 for both.
- Inference: The difference reproduces independently of braid. Keep the
  missing-program assertion and verify on native x86_64 Linux.

### F21 -- stable suite passes on the migration branch

- Status: Passed on aarch64-darwin with the new pin in F1 and the migration
  edits based on `802467c5`.
- Observation: `just capture-all-fixtures`, `just test-rust` (including the
  serial state-mode checks), `just test-parsers` and `just test-all` passed.
  The stable set covers 193 checks and 21 repros here. Clippy exited zero
  with the warnings in F11.
- Observation: The scrub repro now starts with a different preset and launch
  rate. Both disks showed the explicit rate during the running scrub and
  both restored the preset after completion. This supersedes F14's proposed
  timing comparison with an unlimited run.
- Limitation: Nix rejected each x86_64 hotplug test in the ledger before
  boot. The configured Linux builder lacks the `nixos-test` feature. Verify
  those tests and F20's package build on a native x86_64 Linux builder
  with KVM and NixOS test support.

### F22 -- native Linux passed after selecting a hotplug-capable bus

- Status: Ran on native x86_64 NixOS 26.11 with nested KVM. Resolves the
  verification gaps in F20 and F21.
- Inputs: An archive of `474936a2`, followed by the same archive with the
  test-only machine selection in `flake.nix#hotplugTest`. Run Nix with
  `--no-link --max-jobs 1 --cores 2` against the wrapped package and the
  four `reproChecks.x86_64-linux` targets in the ledger.
- Observation: The package built, including the missing-program test in F20.
  All four original guests booted as Q35 and timed out waiting for the
  disk's by-id link to disappear. Printing the monitor reply in the idle
  journal case exposed `Error: Bus 'pcie.0' does not support hotplugging`.
  The `pc` alias still booted Q35. Selecting `pc-i440fx-11.1` explicitly
  booted i440FX and allowed removal without changing any guest assertions.
- Results: Both kernel journal cases (idle and I/O) and both udev cases
  (idle and I/O) passed. The regular flake targets with the fix reused
  those same successful Nix outputs. The package output stayed identical.
