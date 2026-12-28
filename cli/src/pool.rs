use crate::cmd::{CmdError, CmdRequest, CommandRunner, ONE_DISK_PROFILES, RawCommandOutput, Step};
use crate::filesystem::Filesystem;
use crate::parse::parse_btrfs_df_json;
use crate::probe::probe_pool;
use crate::progress::{
    self, ProgressOutput, run_device_remove_with_progress, run_replace_with_progress,
    run_with_progress,
};
use crate::repair_hint;
use crate::status_tag::{StatusTag, color_enabled_for_stderr, emit_status, status_line};
use crate::types::{Devid, LuksUuid, MapperName, MountPoint, PoolState};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum PoolError {
    #[error("command failed: {0}")]
    Cmd(#[from] CmdError),
    #[error("{0}")]
    Failed(String),
}

/// Identity record per present pool device captured at planning time and
/// again at execution-time validation. Equality fails on any field change,
/// catching same-mapper replacement (cryptsetup close + open on a different
/// LUKS device under the same `braid-<name>` mapper between plan and
/// execute), which a mapper-name-only comparison would miss.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub devid: Devid,
    pub luks_uuid: LuksUuid,
}

/// Structured drift summary returned by `validate_pool_topology` on
/// mismatch. The caller wraps the returned drift with its own
/// remediation. The struct exposes the derived `target_present` and
/// `target_null_underlying` flags, and the devid sets a reopen hint needs,
/// so callers can route the hot-unplug case without re-probing.
#[derive(Debug)]
pub struct TopologyDrift {
    /// `None` when the probe succeeded; `Some(message)` when probing
    /// itself failed.
    pub probe_error: Option<String>,
    pub target_present: bool,
    pub target_null_underlying: bool,
    pub expected_present_identities: BTreeMap<MapperName, DeviceIdentity>,
    pub observed_present_identities: BTreeMap<MapperName, DeviceIdentity>,
    pub observed_missing_count: u64,
    /// Devids whose open mapper reads `device: (null)`, promoted or not,
    /// sorted. With `observed_missing_devids` they feed
    /// `repair_hint::hot_unplug_reopen`, which covers every listed devid in
    /// both its disk-back and disk-gone steps.
    pub observed_null_underlying_devids: Vec<Devid>,
    /// btrfs-MISSING devids from the same probe.
    pub observed_missing_devids: Vec<Devid>,
}

impl TopologyDrift {
    /// True when the target mapper is gone from the live pool AND its
    /// dm-crypt node still resolves but cryptsetup reports `device: (null)`.
    /// Distinct recovery flow: re-plug does NOT self-heal the mapper.
    pub fn is_target_hot_unplug(&self) -> bool {
        !self.target_present && self.target_null_underlying
    }

    /// Brief drift summary for embedding in error messages. Names the
    /// observed deltas (missing, added, identity-changed) so an operator
    /// can tell whether a disk was added/removed vs. replaced under the
    /// same mapper. Callers append the remediation suffix; this helper
    /// is position-neutral on purpose.
    pub fn detail(&self) -> String {
        if let Some(err) = &self.probe_error {
            return format!("topology validation probe failed: {err}");
        }
        let expected_keys: std::collections::BTreeSet<&MapperName> =
            self.expected_present_identities.keys().collect();
        let observed_keys: std::collections::BTreeSet<&MapperName> =
            self.observed_present_identities.keys().collect();

        let mut parts = Vec::<String>::new();
        let missing: Vec<&MapperName> = expected_keys.difference(&observed_keys).copied().collect();
        let added: Vec<&MapperName> = observed_keys.difference(&expected_keys).copied().collect();
        let mut identity_changed: Vec<String> = Vec::new();
        for key in expected_keys.intersection(&observed_keys) {
            let expected_id = &self.expected_present_identities[*key];
            let observed_id = &self.observed_present_identities[*key];
            if expected_id != observed_id {
                identity_changed.push(format!(
                    "{} (expected devid={} luks_uuid={}, observed devid={} luks_uuid={})",
                    key,
                    expected_id.devid,
                    expected_id.luks_uuid,
                    observed_id.devid,
                    observed_id.luks_uuid,
                ));
            }
        }

        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|m| m.as_str().to_owned()).collect();
            parts.push(format!("expected but absent: {}", names.join(", ")));
        }
        if !added.is_empty() {
            let names: Vec<String> = added.iter().map(|m| m.as_str().to_owned()).collect();
            parts.push(format!("observed but unexpected: {}", names.join(", ")));
        }
        if !identity_changed.is_empty() {
            parts.push(format!("identity changed: {}", identity_changed.join("; ")));
        }
        if self.observed_missing_count > 0 {
            parts.push(format!(
                "{} btrfs-MISSING device{}",
                self.observed_missing_count,
                if self.observed_missing_count == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        }
        if self.is_target_hot_unplug() {
            parts.push(
                "target mapper present in pool table but cryptsetup reports \
                 `device: (null)` (null-underlying / hot-unplug)"
                    .to_owned(),
            );
        }

        if parts.is_empty() {
            "topology changed between plan and execute".to_owned()
        } else {
            format!(
                "topology changed between plan and execute: {}",
                parts.join("; ")
            )
        }
    }
}

/// Execution-time validation that the live pool topology matches the
/// planner's exact identity snapshot. Returns `Err(TopologyDrift)` on
/// probe failure, target absence, missing-device drift, mapper-set
/// mismatch, or per-mapper identity drift (devid or luks_uuid changed
/// for the same mapper name).
///
/// **Post-journal gate.** It guards the window between
/// `journal::write_journal` and the first btrfs mutation, so its caller
/// wraps the drift with the `braid recover` remediation, and a failure
/// intentionally preserves `pending-op.json` so the recovery flow can
/// replay/reconcile. Before the journal a command re-runs its whole
/// planner instead, which covers these checks and every other planner
/// check (docs/design/decisions/012-intent-cli.md#enospc-pre-flight-check).
pub fn validate_pool_topology<R: CommandRunner + Sync, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    mount_point: &MountPoint,
    target_mapper: &str,
    expected_present_identities: &BTreeMap<MapperName, DeviceIdentity>,
) -> Result<(), TopologyDrift> {
    let pool = match probe_pool(runner, fs, mount_point) {
        Ok(p) => p,
        Err(e) => {
            return Err(TopologyDrift {
                probe_error: Some(e.to_string()),
                target_present: false,
                target_null_underlying: false,
                expected_present_identities: expected_present_identities.clone(),
                observed_present_identities: BTreeMap::new(),
                observed_missing_count: 0,
                observed_null_underlying_devids: Vec::new(),
                observed_missing_devids: Vec::new(),
            });
        }
    };
    let observed_present_identities: BTreeMap<MapperName, DeviceIdentity> = pool
        .devices
        .iter()
        .map(|d| {
            (
                d.mapper.clone(),
                DeviceIdentity {
                    devid: d.devid,
                    luks_uuid: d.luks_uuid.clone(),
                },
            )
        })
        .collect();
    let target_present = observed_present_identities
        .keys()
        .any(|m| m.as_str() == target_mapper);
    let target_null_underlying = pool
        .null_underlying
        .iter()
        .any(|n| n.mapper.as_str() == target_mapper);

    let identities_match = observed_present_identities == *expected_present_identities;
    let no_missing = pool.missing_count == 0;
    if identities_match && no_missing && target_present {
        return Ok(());
    }
    Err(TopologyDrift {
        probe_error: None,
        target_present,
        target_null_underlying,
        expected_present_identities: expected_present_identities.clone(),
        observed_present_identities,
        observed_missing_count: pool.missing_count,
        observed_null_underlying_devids: pool
            .null_underlying
            .iter()
            .map(|n| n.devid)
            .collect::<std::collections::BTreeSet<Devid>>()
            .into_iter()
            .collect(),
        observed_missing_devids: pool.missing_devids,
    })
}

/// Add a device to an existing btrfs pool.
pub fn pool_add_device<R: CommandRunner + Sync>(
    runner: &R,
    device: &str,
    mount_point: &MountPoint,
    force: bool,
) -> Result<(), PoolError> {
    if force {
        let scan_result = runner.run(&CmdRequest::BtrfsDeviceScanForget {
            devices: vec![device.to_owned()],
        })?;
        if scan_result.exit_status != 0 {
            return Err(PoolError::Failed(format!(
                "btrfs device scan --forget failed (exit {}): {}",
                scan_result.exit_status,
                scan_result.stderr.trim()
            )));
        }

        let wipe_result = runner.run(&CmdRequest::WipefsBtrfs {
            device: device.to_owned(),
        })?;
        if wipe_result.exit_status != 0 {
            return Err(PoolError::Failed(format!(
                "wipefs --types btrfs failed (exit {}): {}",
                wipe_result.exit_status,
                wipe_result.stderr.trim()
            )));
        }
    }

    let result = runner.run(&CmdRequest::BtrfsDeviceAdd {
        device: device.to_owned(),
        mount_point: mount_point.clone(),
        force,
    })?;
    if result.exit_status != 0 {
        return Err(PoolError::Failed(format!(
            "btrfs device add failed (exit {}): {}",
            result.exit_status,
            result.stderr.trim()
        )));
    }
    Ok(())
}

/// Build a `PoolError::Failed` for a balance command, detecting ENOSPC and
/// appending a recovery hint when present.
fn balance_error(label: &str, mount_point: &MountPoint, result: &RawCommandOutput) -> PoolError {
    let stderr = result.stderr.to_lowercase();
    if stderr.contains("no space left") {
        PoolError::Failed(format!(
            concat!(
                "{label} failed (exit {exit_status}): {stderr}\n",
                "hint: ENOSPC during balance -- this is usually data-chunk ",
                "fragmentation, occasionally metadata pressure.\n",
                "  1) diagnose: `btrfs filesystem usage {mount_point}` -- look at ",
                "Device unallocated and the Data/Metadata Used vs Total lines.\n",
                "  2) if data is tight: `btrfs balance start -dusage=0 {mount_point}` ",
                "(then -dusage=20, -dusage=50 if needed) to compact data chunks.\n",
                "  3) if metadata is tight: delete files to free space; do not ",
                "rebalance metadata chunks."
            ),
            label = label,
            exit_status = result.exit_status,
            stderr = result.stderr.trim(),
            mount_point = mount_point,
        ))
    } else {
        PoolError::Failed(format!(
            "{label} failed (exit {}): {}",
            result.exit_status,
            result.stderr.trim(),
        ))
    }
}

/// Build a `PoolError::Failed` for `btrfs replace start`, detecting the
/// scrub-collision rejection and appending a recovery hint. The kernel's
/// `--enqueue` wait does not cover scrub (scrub is not in the `exclusive_op`
/// set), so the only way out is for the operator to wait or cancel scrub.
fn replace_error(mount_point: &MountPoint, result: &RawCommandOutput) -> PoolError {
    let stderr = result.stderr.to_lowercase();
    if stderr.contains("scrub is in progress") {
        PoolError::Failed(format!(
            "btrfs replace failed (exit {}): {}\nhint: a scrub is currently running -- check progress with `braid status`, or run `btrfs scrub cancel {mount_point}` to abort it before retrying",
            result.exit_status,
            result.stderr.trim(),
        ))
    } else {
        PoolError::Failed(format!(
            "btrfs replace failed (exit {}): {}",
            result.exit_status,
            result.stderr.trim(),
        ))
    }
}

/// Recovery context for a failed `btrfs device remove`, because present-disk
/// removal and missing-device cleanup require different operator followups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveContext {
    Live,
    Missing,
}

/// Build a `PoolError::Failed` for `btrfs device remove`, decoding the
/// kernel's min-devices rejection and appending a recovery hint that accounts
/// for braid's already-written pending operation journal.
fn device_remove_error(
    ctx: RemoveContext,
    mount_point: &MountPoint,
    result: &RawCommandOutput,
) -> PoolError {
    let stderr = result.stderr.to_lowercase();
    if stderr.contains("unable to go below") {
        let hint = match ctx {
            RemoveContext::Live => format!(
                "a non-RAID1 chunk likely requires more devices than will remain. \
                 Inspect with `btrfs filesystem usage {mount_point}`, then \
                 `btrfs balance start -dconvert=raid1 -mconvert=raid1 -f {mount_point}` \
                 to convert it back to RAID1, then `braid recover` to clear the \
                 pending operation, then retry `braid remove`."
            ),
            RemoveContext::Missing => {
                let repair_command = repair_hint::missing_replace_command(None);
                let status_hint = repair_hint::see_missing_names_in_status(1);
                format!(
                    "a non-RAID1 chunk requires more devices than will remain. \
                     While a device is missing, do not lower redundancy -- \
                     repair the missing device instead. Run `braid recover` to \
                     clear the pending operation, then `{repair_command}` \
                     to rebuild data onto a replacement disk. {status_hint}"
                )
            }
        };
        PoolError::Failed(format!(
            "btrfs device remove failed (exit {}): {}\nhint: {hint}",
            result.exit_status,
            result.stderr.trim(),
        ))
    } else {
        PoolError::Failed(format!(
            "btrfs device remove failed (exit {}): {}",
            result.exit_status,
            result.stderr.trim(),
        ))
    }
}

/// The RAID1 convert balance an operation owes once its membership change
/// commits. One value picks the btrfs command, the dry-run rows and the skip
/// line, so live add, recover's replay and recover's preview cannot run or
/// show different balances for the same op. It owns no gate: every variant
/// spends a `Raid1Host` from `pool_can_host_raid1`. See
/// docs/internals/btrfs/balance-soft.md for where each one runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwedRaid1Balance {
    /// Hard convert after `btrfs device add`. It rewrites every chunk, so
    /// copies spread onto the new disk. On an already-RAID1 pool a soft
    /// convert skips every chunk and leaves a 3rd or later disk empty.
    Grow,
    /// Soft convert after a degraded pool is whole again. It converts only
    /// chunks that are not RAID1 yet, the `single` chunks a pool writes
    /// while it has fewer than two devices, and skips the rest.
    RestoreSingle,
}

impl OwedRaid1Balance {
    /// The `btrfs balance` request this balance issues, shared by `run` and
    /// the dry-run rows so preview and execute name one command.
    pub(crate) fn command(self, mount_point: &MountPoint) -> CmdRequest {
        let mount_point = mount_point.clone();
        match self {
            OwedRaid1Balance::Grow => CmdRequest::BtrfsBalanceRaid1 { mount_point },
            OwedRaid1Balance::RestoreSingle => CmdRequest::BtrfsBalanceRaid1Soft { mount_point },
        }
    }

    /// Run this balance on the pool `host` vouches for. The only way to spend
    /// a `Raid1Host`, so every RAID1 convert names what it owes.
    pub(crate) fn run<R: CommandRunner + Sync>(
        self,
        runner: &R,
        host: Raid1Host,
        progress: ProgressOutput,
    ) -> Result<(), PoolError> {
        match self {
            OwedRaid1Balance::Grow => pool_balance_raid1(runner, host, progress),
            OwedRaid1Balance::RestoreSingle => pool_balance_raid1_soft(runner, host, progress),
        }
    }

    /// The `[skip]` body printed when the gate finds the pool degraded and
    /// this balance cannot run.
    pub(crate) fn skip_line(self) -> &'static str {
        match self {
            OwedRaid1Balance::Grow => {
                "pool: RAID1 balance skipped -- pool still has a missing device; redundancy \
                 not restored. Run `braid remove-missing` or `braid replace` to restore it."
            }
            OwedRaid1Balance::RestoreSingle => "pool: rebalance skipped -- redundancy not restored",
        }
    }

    /// Print `skip_line` as a `[skip]` status row on stderr.
    pub(crate) fn emit_skipped(self) {
        emit_status(&status_line(
            StatusTag::Skip,
            color_enabled_for_stderr(),
            self.skip_line(),
        ));
    }

    /// Recover's dry-run row for replaying this balance. It shows no command
    /// line, because the replay also waits on a live balance-status check,
    /// and it names the gate's skip condition. `extra_condition` is a further
    /// "if ..." clause one recovery arm can add ahead of the gate's.
    pub(crate) fn replay_preview_step(
        self,
        mount_point: &MountPoint,
        extra_condition: Option<&str>,
    ) -> Step {
        let filters = match self {
            OwedRaid1Balance::Grow => "-dconvert=raid1 -mconvert=raid1",
            OwedRaid1Balance::RestoreSingle => "-dconvert=raid1,soft -mconvert=raid1,soft",
        };
        let extra = extra_condition
            .map(|condition| format!("{condition}, or "))
            .unwrap_or_default();
        let soft_first = self
            .soft_first_note()
            .map(|note| format!("{note}; "))
            .unwrap_or_default();
        Step {
            risk: "long",
            description: format!(
                "btrfs balance {filters} {mount_point} \
                 ({soft_first}skipped {extra}if the pool is degraded or has <2 devices)"
            ),
            commands: vec![],
        }
    }

    /// The preview clause for a step `run` adds on its own when the live pool
    /// calls for it, shared by every preview of this balance. Its command is
    /// not listed, since the probe decides at run time.
    pub(crate) fn soft_first_note(self) -> Option<&'static str> {
        match self {
            OwedRaid1Balance::Grow => {
                Some("a soft pass runs first if an interrupted convert left mixed profiles")
            }
            OwedRaid1Balance::RestoreSingle => None,
        }
    }
}

/// Hard-convert pool to RAID1 with progress display, for
/// `OwedRaid1Balance::Grow`. Spends a `Raid1Host`, so no hard convert runs
/// without the RAID1 gate.
///
/// A pool whose chunk types hold mixed profiles -- what an interrupted
/// convert leaves -- gets the soft convert first. A hard convert over both
/// DUP and RAID1 system chunks fails with ENOSPC, and the soft pass leaves
/// one profile per type. `tests/repro/btrfs-convert-replay-enospc.py` locks
/// both halves. A uniform pool, the usual live add, runs the hard convert
/// alone, so it rewrites its data once.
fn pool_balance_raid1<R: CommandRunner + Sync>(
    runner: &R,
    host: Raid1Host,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let mount_point = &host.mount_point;
    if chunk_profiles_mixed(runner, mount_point)? {
        emit_status(&status_line(
            StatusTag::Wait,
            color_enabled_for_stderr(),
            "pool: finishing an interrupted RAID1 convert before the full rewrite...",
        ));
        run_raid1_convert(
            runner,
            OwedRaid1Balance::RestoreSingle,
            mount_point,
            progress,
        )?;
    }
    run_raid1_convert(runner, OwedRaid1Balance::Grow, mount_point, progress)
}

/// Read the pool's chunk profiles for `pool_balance_raid1`. Fails closed:
/// without the probe a hard convert could walk into the mixed-profile
/// ENOSPC.
fn chunk_profiles_mixed<R: CommandRunner>(
    runner: &R,
    mount_point: &MountPoint,
) -> Result<bool, PoolError> {
    let raw = runner.run(&CmdRequest::BtrfsFilesystemDfJson {
        mount_point: mount_point.clone(),
    })?;
    let df = parse_btrfs_df_json(&raw).map_err(|e| {
        PoolError::Failed(format!(
            "btrfs filesystem df before the RAID1 balance at {mount_point}: {e}"
        ))
    })?;
    Ok(df.has_mixed_chunk_profiles())
}

/// Run one RAID1 convert with progress, mapping a nonzero exit to the
/// balance error for its kind.
fn run_raid1_convert<R: CommandRunner + Sync>(
    runner: &R,
    balance: OwedRaid1Balance,
    mount_point: &MountPoint,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let label = match balance {
        OwedRaid1Balance::Grow => "btrfs balance to RAID1",
        OwedRaid1Balance::RestoreSingle => "btrfs soft balance to RAID1",
    };
    let result = run_with_progress(runner, &balance.command(mount_point), mount_point, progress)?;
    if result.exit_status != 0 {
        return Err(balance_error(label, mount_point, &result));
    }
    Ok(())
}

/// The dry-run step for the convert to `ONE_DISK_PROFILES` that runs before
/// a removal leaves one disk. Shared by `remove`'s 2->1 path and
/// `remove-missing`'s collapse, so both show the same step for the same
/// command.
pub(crate) fn one_disk_convert_preview_step(mount_point: &MountPoint) -> Step {
    Step {
        risk: "long",
        description: format!("btrfs balance (RAID1 -> {})", ONE_DISK_PROFILES.label()),
        commands: vec![CmdRequest::BtrfsBalanceSingle {
            mount_point: mount_point.clone(),
        }],
    }
}

/// Run the convert to `ONE_DISK_PROFILES` between its `[wait]`/`[ok]` rows.
/// The one execute path for the step `one_disk_convert_preview_step` shows,
/// so `remove` and `remove-missing` print the same rows.
pub(crate) fn convert_to_one_disk<R: CommandRunner + Sync>(
    runner: &R,
    mount_point: &MountPoint,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let color_enabled = color_enabled_for_stderr();
    let target = ONE_DISK_PROFILES.label();
    emit_status(&status_line(
        StatusTag::Wait,
        color_enabled,
        &format!("pool: balancing RAID1 to {target}..."),
    ));
    pool_balance_single(runner, mount_point, progress)?;
    emit_status(&status_line(
        StatusTag::Ok,
        color_enabled,
        &format!("pool: balanced to {target}"),
    ));
    Ok(())
}

/// Convert to `ONE_DISK_PROFILES`, with progress. Private, so every
/// caller runs it through `convert_to_one_disk`.
fn pool_balance_single<R: CommandRunner + Sync>(
    runner: &R,
    mount_point: &MountPoint,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let result = run_with_progress(
        runner,
        &CmdRequest::BtrfsBalanceSingle {
            mount_point: mount_point.clone(),
        },
        mount_point,
        progress,
    )?;
    if result.exit_status != 0 {
        return Err(balance_error(
            &format!("btrfs balance to {}", ONE_DISK_PROFILES.label()),
            mount_point,
            &result,
        ));
    }
    Ok(())
}

/// Balance pool to RAID1 (soft: only non-RAID1 chunks) with progress display,
/// for `OwedRaid1Balance::RestoreSingle`. Spends a `Raid1Host`, so no soft
/// convert runs without the RAID1 gate.
fn pool_balance_raid1_soft<R: CommandRunner + Sync>(
    runner: &R,
    host: Raid1Host,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    run_raid1_convert(
        runner,
        OwedRaid1Balance::RestoreSingle,
        &host.mount_point,
        progress,
    )
}

/// Plan-time predicate for whether a pool-mutation op (remove-missing, or
/// replace's missing path) will leave the pool non-degraded with enough
/// survivors to re-mirror. Single source for the `restore_raid1_after_commit`
/// journal flag, the dry-run preview step, and the operator confirmation, so
/// all three always agree. Advisory only: each execute path re-checks live
/// state before it balances.
pub(crate) fn should_restore_raid1(clears_last_missing: bool, present_after: usize) -> bool {
    clears_last_missing && present_after >= 2
}

/// Keeps the normal remove-missing and replace dry-run description aligned
/// with the shared soft-balance command used to restore RAID1 redundancy.
/// Recovery keeps its separate commandless placeholder because replay is
/// conditional on an additional live balance-status check.
pub(crate) fn restore_raid1_preview_step(mount_point: &MountPoint) -> Step {
    Step {
        risk: "long",
        description: "btrfs balance -dconvert=raid1,soft -mconvert=raid1,soft (restore redundancy)"
            .into(),
        commands: vec![OwedRaid1Balance::RestoreSingle.command(mount_point)],
    }
}

/// Proof that `pool_can_host_raid1` found the live pool at `mount_point`
/// whole, with two or more present devices. Private fields, so only that gate
/// mints one, and not `Clone`, so each balance spends a check of its own.
/// `OwedRaid1Balance::run` demands one, so no RAID1 convert runs without the
/// gate.
#[derive(Debug)]
pub struct Raid1Host {
    mount_point: MountPoint,
}

/// Why `pool_can_host_raid1` refused, so each caller can pick its skip line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Raid1HostRefusal {
    /// btrfs counts a member it has no present device for: btrfs-MISSING, or
    /// hot-unplugged with its mapper still open. btrfs still allocates on a
    /// hot-unplugged member, so a convert could put copies on a gone disk.
    Degraded,
    /// Fewer than two present devices: RAID1 needs two copies.
    TooFewDevices,
}

/// The one live-pool gate for RAID1 convert balances: the pool must be whole
/// and have two or more present devices now. A degraded pool reports
/// `Degraded` even when it is also short of devices. `missing_count` counts
/// hot-unplugged members as well as btrfs-MISSING ones, so both refuse.
pub(crate) fn pool_can_host_raid1(
    pool: &PoolState,
    mount_point: &MountPoint,
) -> Result<Raid1Host, Raid1HostRefusal> {
    if pool.missing_count > 0 {
        return Err(Raid1HostRefusal::Degraded);
    }
    if pool.devices.len() < 2 {
        return Err(Raid1HostRefusal::TooFewDevices);
    }
    Ok(Raid1Host {
        mount_point: mount_point.clone(),
    })
}

/// What `balance_if_pool_hosts_raid1` did: ran the caller's balance, or
/// skipped it because the gate refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Raid1BalanceOutcome {
    Balanced,
    Skipped(Raid1HostRefusal),
}

/// Shared gated step for owed RAID1 maintenance: probe the live pool now,
/// mint a `Raid1Host` from that probe, and spend it on the caller's balance.
/// The step owns the probe and the gate, so the live restore and recover's
/// replay check the same thing at the same point. The caller runs its
/// `OwedRaid1Balance` inside `balance`, prints its own status lines, and
/// decides what a skip prints.
pub(crate) fn balance_if_pool_hosts_raid1<R, F, B>(
    runner: &R,
    fs: &F,
    mount_point: &MountPoint,
    balance: B,
) -> Result<Raid1BalanceOutcome, PoolError>
where
    R: CommandRunner,
    F: Filesystem + ?Sized,
    B: FnOnce(Raid1Host) -> Result<(), PoolError>,
{
    let pool = probe_pool(runner, fs, mount_point)
        .map_err(|e| PoolError::Failed(format!("post-operation pool probe failed: {e}")))?;
    match pool_can_host_raid1(&pool, mount_point) {
        Ok(host) => {
            balance(host)?;
            Ok(Raid1BalanceOutcome::Balanced)
        }
        Err(refusal) => Ok(Raid1BalanceOutcome::Skipped(refusal)),
    }
}

/// Run a soft RAID1 rebalance if the operation just transitioned the pool from
/// degraded to non-degraded with >=2 present devices. This restores redundancy
/// for single-profile chunks created during degraded operation (known btrfs bug).
///
/// Post-commit maintenance: it runs in the journal's post phase and never
/// changes membership. `docs/design/decisions/017-runtime-disk-membership.md#mutation-ordering`
/// owns where that phase sits. `pre_op_missing_count` must be the missing count
/// from the pre-op pool probe; it decides whether a restore is owed at all.
/// `balance_if_pool_hosts_raid1` then gates the balance on the live pool, which
/// overrides the plan-time `should_restore_raid1`.
pub fn maybe_restore_raid1<R: CommandRunner + Sync, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    mount_point: &MountPoint,
    pre_op_missing_count: u64,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    if pre_op_missing_count == 0 {
        return Ok(()); // Pool wasn't degraded -- nothing to restore
    }
    let color_enabled = color_enabled_for_stderr();
    let outcome = balance_if_pool_hosts_raid1(runner, fs, mount_point, |host| {
        emit_status(&status_line(
            StatusTag::Wait,
            color_enabled,
            "pool: restoring RAID1 redundancy...",
        ));
        OwedRaid1Balance::RestoreSingle.run(runner, host, progress)?;
        emit_status(&status_line(
            StatusTag::Ok,
            color_enabled,
            "pool: RAID1 redundancy restored",
        ));
        Ok(())
    })?;
    if let Raid1BalanceOutcome::Skipped(_) = outcome {
        OwedRaid1Balance::RestoreSingle.emit_skipped();
    }
    Ok(())
}

/// Present-disk remove entry point for `braid remove`; it removes by mapper
/// path and maps failures through the live-device recovery context. Missing
/// cleanup uses `pool_remove_missing_device` so context and identifier type
/// cannot drift.
pub fn pool_remove_device<R: CommandRunner + Sync>(
    runner: &R,
    device: &str,
    mount_point: &MountPoint,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let result = run_device_remove_with_progress(
        runner,
        &CmdRequest::BtrfsDeviceRemove {
            device: device.to_owned(),
            mount_point: mount_point.clone(),
        },
        progress,
    )?;
    device_remove_result(RemoveContext::Live, mount_point, &result)
}

/// Missing-device cleanup entry point for `braid remove-missing`; it removes by
/// btrfs devid and maps failures through the missing-device recovery context.
/// This is a distinct operation from `pool_remove_device`; the sleeper/sink
/// parameters are only the heartbeat test seam.
pub(crate) fn pool_remove_missing_device<R, S, W>(
    runner: &R,
    missing_devid: Devid,
    mount_point: &MountPoint,
    progress: ProgressOutput,
    sleeper: &S,
    sink: &W,
) -> Result<(), PoolError>
where
    R: CommandRunner + Sync,
    S: progress::Sleeper + ?Sized,
    W: progress::ProgressSink + ?Sized,
{
    let result = progress::run_device_remove_with_progress_using(
        runner,
        &CmdRequest::BtrfsDeviceRemove {
            device: missing_devid.to_string(),
            mount_point: mount_point.clone(),
        },
        progress,
        sleeper,
        sink,
    )?;
    device_remove_result(RemoveContext::Missing, mount_point, &result)
}

fn device_remove_result(
    ctx: RemoveContext,
    mount_point: &MountPoint,
    result: &RawCommandOutput,
) -> Result<(), PoolError> {
    if result.exit_status != 0 {
        return Err(device_remove_error(ctx, mount_point, result));
    }
    Ok(())
}

/// Replace a device in the pool using `btrfs replace start` with progress display.
pub fn pool_replace_device<R: CommandRunner + Sync>(
    runner: &R,
    devid: Devid,
    target_device: &str,
    mount_point: &MountPoint,
    progress: ProgressOutput,
) -> Result<(), PoolError> {
    let result = run_replace_with_progress(
        runner,
        &CmdRequest::BtrfsReplaceStart {
            devid,
            target_device: target_device.to_owned(),
            mount_point: mount_point.clone(),
        },
        mount_point,
        progress,
    )?;
    if result.exit_status != 0 {
        return Err(replace_error(mount_point, &result));
    }
    Ok(())
}

/// Resize a device in the pool to its maximum capacity.
pub fn pool_resize_device<R: CommandRunner + Sync>(
    runner: &R,
    devid: Devid,
    mount_point: &MountPoint,
) -> Result<(), PoolError> {
    let result = runner.run(&CmdRequest::BtrfsFilesystemResize {
        devid,
        mount_point: mount_point.clone(),
    })?;
    if result.exit_status != 0 {
        return Err(PoolError::Failed(format!(
            "btrfs filesystem resize failed (exit {}): {}",
            result.exit_status,
            result.stderr.trim()
        )));
    }
    Ok(())
}

/// Bootstrap the pool: mkfs.btrfs, then mount.
pub fn pool_bootstrap_mount<R: CommandRunner + Sync, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    device: &str,
    mount_point: &MountPoint,
) -> Result<(), PoolError> {
    let mkfs = runner.run(&CmdRequest::MkfsBtrfs {
        device: device.to_owned(),
    })?;
    if mkfs.exit_status != 0 {
        return Err(PoolError::Failed(format!(
            "mkfs.btrfs failed (exit {}): {}",
            mkfs.exit_status,
            mkfs.stderr.trim()
        )));
    }

    // Create mount point directory if needed
    crate::util::ensure_mount_point_dir(fs, mount_point).map_err(PoolError::Failed)?;

    let mount = runner.run(&CmdRequest::Mount {
        device: device.to_owned(),
        mount_point: mount_point.clone(),
    })?;
    if mount.exit_status != 0 {
        return Err(PoolError::Failed(crate::mount::mount_failure(&mount)));
    }
    Ok(())
}

/// Bootstrap the pool with multiple devices in RAID1: mkfs.btrfs -d raid1
/// -m raid1, then mount.
pub fn pool_bootstrap_mount_raid1<R: CommandRunner + Sync, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    devices: &[String],
    mount_point: &MountPoint,
) -> Result<(), PoolError> {
    let mkfs = runner.run(&CmdRequest::MkfsBtrfsRaid1 {
        devices: devices.to_vec(),
    })?;
    if mkfs.exit_status != 0 {
        return Err(PoolError::Failed(format!(
            "mkfs.btrfs RAID1 failed (exit {}): {}",
            mkfs.exit_status,
            mkfs.stderr.trim()
        )));
    }

    crate::util::ensure_mount_point_dir(fs, mount_point).map_err(PoolError::Failed)?;

    let mount = runner.run(&CmdRequest::Mount {
        device: devices[0].clone(),
        mount_point: mount_point.clone(),
    })?;
    if mount.exit_status != 0 {
        return Err(PoolError::Failed(crate::mount::mount_failure(&mount)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::{MockRunner, RawCommandOutput};
    use crate::config::mapper_name;
    use crate::progress::{self, ProgressOutput};
    use crate::test_fixtures::{MockDmTable, canonical_luks_uuid};
    use crate::types::DiskName;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    fn ok_raw() -> RawCommandOutput {
        RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: String::new(),
            exit_status: 0,
        }
    }

    fn mp() -> MountPoint {
        MountPoint::new("/mnt/storage".into())
    }

    // Intent: the shared live-plan preview step pins the operator wording,
    //   risk, and representative soft-balance command in one place.
    // Why it exists: replace and remove-missing formerly built identical
    //   steps independently, allowing their dry-run output to drift.
    // Scenario: either command clears the last missing device and previews
    //   the follow-up RAID1 redundancy restoration.
    #[test]
    fn restore_raid1_preview_step_pins_rendered_contract() {
        assert_eq!(
            Step::render_dry_run(&[restore_raid1_preview_step(&mp())]),
            "[long] btrfs balance -dconvert=raid1,soft -mconvert=raid1,soft (restore redundancy)\n\
$ btrfs balance start --enqueue '-dconvert=raid1,soft' '-mconvert=raid1,soft' /mnt/storage\n"
        );
    }

    #[test]
    // Intent: single-device bootstrap formats and mounts without a btrfs
    // probe round-trip.
    // Why it exists: mapper ownership is enforced before this helper, so the
    // helper should be a narrow mkfs + mount wrapper.
    // Scenario: first disk in a new pool was just LUKS-formatted and opened;
    // the mapper has no btrfs filesystem yet.
    fn pool_bootstrap_mount_runs_mkfs_when_fresh() {
        let device = "/dev/mapper/braid-disk1";
        let mount_point = mp();
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MkfsBtrfs {
                    device: device.into(),
                },
                ok_raw(),
            )
            .with_output(
                CmdRequest::Mount {
                    device: device.into(),
                    mount_point: mount_point.clone(),
                },
                ok_raw(),
            );

        pool_bootstrap_mount(&runner, &RestoreFs::default(), device, &mount_point).unwrap();

        assert_eq!(
            runner.requests(),
            vec![
                CmdRequest::MkfsBtrfs {
                    device: device.into(),
                },
                CmdRequest::Mount {
                    device: device.into(),
                    mount_point,
                },
            ]
        );
    }

    #[test]
    // Intent: RAID1 bootstrap formats and mounts without per-device btrfs
    // probe round-trips.
    // Why it exists: mapper ownership is enforced before this helper, so the
    // helper should be a narrow mkfs RAID1 + mount wrapper.
    // Scenario: a new pool is bootstrapped from two freshly opened LUKS
    // mappers.
    fn pool_bootstrap_mount_raid1_runs_mkfs_when_all_fresh() {
        let devices = vec![
            "/dev/mapper/braid-disk1".to_owned(),
            "/dev/mapper/braid-disk2".to_owned(),
        ];
        let mount_point = mp();
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MkfsBtrfsRaid1 {
                    devices: devices.clone(),
                },
                ok_raw(),
            )
            .with_output(
                CmdRequest::Mount {
                    device: devices[0].clone(),
                    mount_point: mount_point.clone(),
                },
                ok_raw(),
            );

        pool_bootstrap_mount_raid1(&runner, &RestoreFs::default(), &devices, &mount_point).unwrap();

        assert_eq!(
            runner.requests(),
            vec![
                CmdRequest::MkfsBtrfsRaid1 {
                    devices: devices.clone(),
                },
                CmdRequest::Mount {
                    device: devices[0].clone(),
                    mount_point,
                },
            ]
        );
    }

    // Intent: bootstrap reports the mount error with a kernel log command.
    // Why it exists: mount can omit the Btrfs reason after mkfs succeeds.
    // Scenario: the first mount fails on a new single-disk or RAID1 pool.
    #[test]
    fn pool_bootstrap_mount_failure_points_to_kernel_log() {
        let devices = vec![
            String::from("/dev/mapper/braid-a"),
            String::from("/dev/mapper/braid-b"),
        ];
        for raid1 in [false, true] {
            let mkfs = if raid1 {
                CmdRequest::MkfsBtrfsRaid1 {
                    devices: devices.clone(),
                }
            } else {
                CmdRequest::MkfsBtrfs {
                    device: devices[0].clone(),
                }
            };
            let runner = MockRunner::default()
                .with_output(mkfs, ok_raw())
                .with_output(
                    CmdRequest::Mount {
                        device: devices[0].clone(),
                        mount_point: mp(),
                    },
                    RawCommandOutput {
                        exit_status: 32,
                        stderr: "wrong fs type".into(),
                        ..ok_raw()
                    },
                );
            let fs = RestoreFs::default();
            let result = if raid1 {
                pool_bootstrap_mount_raid1(&runner, &fs, &devices, &mp())
            } else {
                pool_bootstrap_mount(&runner, &fs, &devices[0], &mp())
            };
            let msg = result.unwrap_err().to_string();
            assert!(
                msg.starts_with("mount failed (exit 32): wrong fs type"),
                "{msg}"
            );
            assert!(
                msg.contains("sudo journalctl -k -b --since '5 minutes ago' --grep BTRFS"),
                "{msg}"
            );
        }
    }

    #[test]
    // Intent: a mount-point mkdir failure aborts single-device bootstrap with a
    // named PoolError::Failed("could not create mount point ...") and no mount.
    // Why it exists: bootstrap formats the disk before creating the mount
    // point; the swallowed `let _ = create_dir_all(...)` used to resurface as
    // an opaque kernel `mount` failure a step later. Routing through the
    // Filesystem seam is only worthwhile if that failure is fail-closed.
    // Scenario: a fresh single-disk pool whose mount-point parent is a
    // non-directory, so create_dir_all cannot create the directory.
    fn pool_bootstrap_mount_surfaces_mkdir_failure_before_mount() {
        let device = "/dev/mapper/braid-disk1";
        let mount_point = mp();
        // mkfs runs before the mkdir; Mount is intentionally NOT wired.
        let runner = MockRunner::default().with_output(
            CmdRequest::MkfsBtrfs {
                device: device.into(),
            },
            ok_raw(),
        );
        let fs = crate::test_fixtures::MockFs::unmounted(vec![])
            .with_create_dir_error(std::io::ErrorKind::PermissionDenied);

        let err = pool_bootstrap_mount(&runner, &fs, device, &mount_point)
            .expect_err("mkdir failure must abort bootstrap");
        assert!(!err.to_string().contains("journalctl"));
        match err {
            PoolError::Failed(msg) => assert!(
                msg.contains("could not create mount point"),
                "unexpected message: {msg}"
            ),
            other => panic!("expected PoolError::Failed, got {other:?}"),
        }
        assert!(
            !runner
                .requests()
                .iter()
                .any(|r| matches!(r, CmdRequest::Mount { .. })),
            "no mount must be attempted after a mkdir failure"
        );
    }

    #[test]
    // Intent: a mount-point mkdir failure aborts RAID1 bootstrap with a named
    // PoolError::Failed("could not create mount point ...") and no mount.
    // Why it exists: the RAID1 bootstrap path has the same swallowed-mkdir
    // defect as the single-device path; both must surface the failure
    // fail-closed through the Filesystem seam.
    // Scenario: a fresh two-disk RAID1 pool whose mount-point parent is a
    // non-directory, so create_dir_all cannot create the directory.
    fn pool_bootstrap_mount_raid1_surfaces_mkdir_failure_before_mount() {
        let devices = vec![
            "/dev/mapper/braid-disk1".to_owned(),
            "/dev/mapper/braid-disk2".to_owned(),
        ];
        let mount_point = mp();
        let runner = MockRunner::default().with_output(
            CmdRequest::MkfsBtrfsRaid1 {
                devices: devices.clone(),
            },
            ok_raw(),
        );
        let fs = crate::test_fixtures::MockFs::unmounted(vec![])
            .with_create_dir_error(std::io::ErrorKind::PermissionDenied);

        let err = pool_bootstrap_mount_raid1(&runner, &fs, &devices, &mount_point)
            .expect_err("mkdir failure must abort RAID1 bootstrap");
        assert!(!err.to_string().contains("journalctl"));
        match err {
            PoolError::Failed(msg) => assert!(
                msg.contains("could not create mount point"),
                "unexpected message: {msg}"
            ),
            other => panic!("expected PoolError::Failed, got {other:?}"),
        }
        assert!(
            !runner
                .requests()
                .iter()
                .any(|r| matches!(r, CmdRequest::Mount { .. })),
            "no mount must be attempted after a mkdir failure"
        );
    }

    #[test]
    fn pool_add_device_without_force_runs_only_device_add() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsDeviceAdd {
                device: "/dev/mapper/braid-new".into(),
                mount_point: mp(),
                force: false,
            },
            ok_raw(),
        );

        pool_add_device(&runner, "/dev/mapper/braid-new", &mp(), false).unwrap();

        assert_eq!(
            runner.requests(),
            vec![CmdRequest::BtrfsDeviceAdd {
                device: "/dev/mapper/braid-new".into(),
                mount_point: mp(),
                force: false,
            }]
        );
    }

    #[test]
    fn pool_add_device_with_force_forgets_wipes_then_adds() {
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::BtrfsDeviceScanForget {
                    devices: vec!["/dev/mapper/braid-returned".into()],
                },
                ok_raw(),
            )
            .with_output(
                CmdRequest::WipefsBtrfs {
                    device: "/dev/mapper/braid-returned".into(),
                },
                ok_raw(),
            )
            .with_output(
                CmdRequest::BtrfsDeviceAdd {
                    device: "/dev/mapper/braid-returned".into(),
                    mount_point: mp(),
                    force: true,
                },
                ok_raw(),
            );

        pool_add_device(&runner, "/dev/mapper/braid-returned", &mp(), true).unwrap();

        assert_eq!(
            runner.requests(),
            vec![
                CmdRequest::BtrfsDeviceScanForget {
                    devices: vec!["/dev/mapper/braid-returned".into()],
                },
                CmdRequest::WipefsBtrfs {
                    device: "/dev/mapper/braid-returned".into(),
                },
                CmdRequest::BtrfsDeviceAdd {
                    device: "/dev/mapper/braid-returned".into(),
                    mount_point: mp(),
                    force: true,
                },
            ]
        );
    }

    use crate::cmd::CmdError;

    #[derive(Default)]
    struct RemoveGate {
        released: bool,
        done: bool,
    }

    #[derive(Clone)]
    struct BlockingRemoveRunner {
        gate: Arc<(Mutex<RemoveGate>, Condvar)>,
    }

    impl BlockingRemoveRunner {
        fn new() -> Self {
            Self {
                gate: Arc::new((Mutex::new(RemoveGate::default()), Condvar::new())),
            }
        }

        fn gate(&self) -> Arc<(Mutex<RemoveGate>, Condvar)> {
            Arc::clone(&self.gate)
        }
    }

    impl CommandRunner for BlockingRemoveRunner {
        fn run(&self, request: &CmdRequest) -> Result<RawCommandOutput, CmdError> {
            match request {
                CmdRequest::BtrfsDeviceRemove { .. } => {
                    let (lock, cvar) = &*self.gate;
                    let mut state = lock.lock().unwrap();
                    while !state.released {
                        state = cvar.wait(state).unwrap();
                    }
                    state.done = true;
                    cvar.notify_all();
                    Ok(ok_raw())
                }
                _ => Err(CmdError::MissingMock),
            }
        }

        fn run_with_stdin(
            &self,
            request: &CmdRequest,
            _stdin: &[u8],
        ) -> Result<RawCommandOutput, CmdError> {
            self.run(request)
        }
    }

    #[derive(Default)]
    struct FakeSleeper {
        calls: Mutex<Vec<Duration>>,
    }

    impl FakeSleeper {
        fn calls(&self) -> Vec<Duration> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl progress::Sleeper for FakeSleeper {
        fn sleep(&self, duration: Duration) {
            self.calls.lock().unwrap().push(duration);
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        lines: Mutex<Vec<String>>,
        jsons: Mutex<Vec<String>>,
        clears: AtomicUsize,
        gate: Option<Arc<(Mutex<RemoveGate>, Condvar)>>,
    }

    impl RecordingSink {
        fn with_gate(gate: Arc<(Mutex<RemoveGate>, Condvar)>) -> Self {
            Self {
                gate: Some(gate),
                ..Self::default()
            }
        }

        fn lines(&self) -> Vec<String> {
            self.lines.lock().unwrap().clone()
        }

        fn clears(&self) -> usize {
            self.clears.load(Ordering::SeqCst)
        }

        fn release_worker_and_wait(&self) {
            let Some(gate) = &self.gate else {
                return;
            };
            let (lock, cvar) = &**gate;
            let mut state = lock.lock().unwrap();
            state.released = true;
            cvar.notify_all();
            while !state.done {
                state = cvar.wait(state).unwrap();
            }
        }
    }

    impl progress::ProgressSink for RecordingSink {
        fn write_line(&self, msg: &str) {
            self.lines.lock().unwrap().push(msg.to_owned());
            self.release_worker_and_wait();
        }

        fn write_json(&self, msg: &str) {
            self.jsons.lock().unwrap().push(msg.to_owned());
            self.release_worker_and_wait();
        }

        fn clear(&self) {
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
    }

    /*
     * Intent: pool_remove_missing_device routes device removal through the
     * heartbeat progress helper.
     * Why it exists: the pool layer owns the btrfs device-remove call; a
     * direct runner.run here would make slow removals silent again.
     * Scenario: a mocked remove blocks until the first human heartbeat is
     * written, then completes successfully.
     */
    #[test]
    fn pool_remove_missing_device_emits_heartbeat() {
        let runner = BlockingRemoveRunner::new();
        let sleeper = FakeSleeper::default();
        let sink = RecordingSink::with_gate(runner.gate());

        let result = pool_remove_missing_device(
            &runner,
            Devid::new(2),
            &mp(),
            ProgressOutput::Human,
            &sleeper,
            &sink,
        );

        assert!(result.is_ok(), "pool remove should succeed: {result:?}");
        let lines = sink.lines();
        assert!(
            !lines.is_empty(),
            "expected pool remove to emit a heartbeat"
        );
        assert_eq!(
            lines[0],
            progress::format_device_remove_heartbeat(progress::HEARTBEAT_INTERVAL)
        );
        assert_eq!(sink.clears(), 1, "human progress should clear once");
        assert!(
            sleeper.calls().contains(&progress::HEARTBEAT_INTERVAL),
            "pool remove should sleep at the configured heartbeat interval"
        );
    }

    /// Recording runner that models a post-operation pool state for
    /// maybe_restore_raid1 tests.
    #[derive(Clone)]
    struct RestoreRunner {
        log: Arc<Mutex<Vec<CmdRequest>>>,
        /// Number of missing devices in the post-op pool probe
        post_missing_count: u64,
        /// Number of present devices in the post-op pool probe
        post_present_count: usize,
        /// If true, make the post-op probe fail
        probe_fails: bool,
    }

    impl RestoreRunner {
        fn new(post_missing: u64, post_present: usize) -> Self {
            Self {
                log: Arc::new(Mutex::new(Vec::new())),
                post_missing_count: post_missing,
                post_present_count: post_present,
                probe_fails: false,
            }
        }

        fn failing_probe() -> Self {
            Self {
                log: Arc::new(Mutex::new(Vec::new())),
                post_missing_count: 0,
                post_present_count: 0,
                probe_fails: true,
            }
        }

        fn calls(&self) -> Vec<CmdRequest> {
            self.log.lock().unwrap().clone()
        }

        /// The filesystem matching the post-op probe: each present
        /// `braid-diskN` open over its canonical LUKS UUID.
        fn fs(&self) -> RestoreFs {
            RestoreFs {
                dm: (1..=self.post_present_count as u64).fold(
                    MockDmTable::default(),
                    |table, n| {
                        table.with_luks(&format!("braid-disk{n}"), canonical_luks_uuid(n).as_str())
                    },
                ),
            }
        }
    }

    impl CommandRunner for RestoreRunner {
        fn run(&self, request: &CmdRequest) -> Result<RawCommandOutput, CmdError> {
            self.log.lock().unwrap().push(request.clone());

            match request {
                CmdRequest::BtrfsFilesystemShow { .. } => {
                    if self.probe_fails {
                        return Err(CmdError::Failed(
                            "btrfs filesystem show: mock failure".to_owned(),
                        ));
                    }
                    let mut lines =
                        String::from("Label: none  uuid: cc86845b-aec3-408e-bef5-553affc1f2b1\n");
                    let total = self.post_present_count as u64 + self.post_missing_count;
                    lines.push_str(&format!("\tTotal devices {total} FS bytes used 16.17MiB\n"));
                    for i in 0..self.post_present_count {
                        lines.push_str(&format!(
                            "\tdevid    {} size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk{}\n",
                            i + 1, i + 1
                        ));
                    }
                    if self.post_missing_count > 0 {
                        lines.push_str("\t*** Some devices missing\n");
                    }
                    Ok(RawCommandOutput {
                        cmd: String::new(),
                        stdout: lines,
                        stderr: String::new(),
                        exit_status: 0,
                    })
                }
                CmdRequest::CryptsetupStatus { mapper } => Ok(RawCommandOutput {
                    cmd: String::new(),
                    stdout: format!(
                        "{mapper} is active and is in use.\n  type:    LUKS2\n  device:  /dev/vdb\n  mode:    read/write\n"
                    ),
                    stderr: String::new(),
                    exit_status: 0,
                }),
                CmdRequest::BtrfsBalanceRaid1Soft { .. } => Ok(ok_raw()),
                CmdRequest::BtrfsBalanceStatus { .. } => Ok(RawCommandOutput {
                    cmd: String::new(),
                    stdout: "No balance found on '/mnt/storage'\n".to_owned(),
                    stderr: String::new(),
                    exit_status: 0,
                }),
                _ => Err(CmdError::MissingMock),
            }
        }

        fn run_with_stdin(
            &self,
            request: &CmdRequest,
            _stdin: &[u8],
        ) -> Result<RawCommandOutput, CmdError> {
            self.run(request)
        }
    }

    /// Mounted-pool filesystem whose sysfs dm table holds the mappers a
    /// test runner reports open.
    #[derive(Default)]
    struct RestoreFs {
        dm: MockDmTable,
    }

    impl Filesystem for RestoreFs {
        fn exists(&self, _path: &str) -> bool {
            false
        }

        fn is_block_device(&self, _path: &str) -> bool {
            false
        }

        fn read_to_string(&self, path: &str) -> Result<String, std::io::Error> {
            if path == "/proc/self/mountinfo" {
                return Ok(
                    "36 35 0:32 / /mnt/storage rw shared:1 - btrfs /dev/mapper/braid-disk1 rw\n"
                        .to_string(),
                );
            }
            self.dm
                .read_to_string(path)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "mock"))
        }

        fn list_dir(&self, path: &str) -> Result<Vec<String>, std::io::Error> {
            Ok(self.dm.list_dir(path).unwrap_or_default())
        }

        fn claim_exclusive(&self, _path: &str) -> Result<(), std::io::Error> {
            unreachable!("RestoreFs: never formats a disk; claim_exclusive must never be called")
        }

        fn create_dir_all(&self, _path: &str) -> Result<(), std::io::Error> {
            Ok(())
        }
    }

    #[test]
    // Intent: maybe_restore_raid1 is a no-op when pre_op_missing_count == 0.
    // Why: if the pool wasn't degraded before the operation, there are no
    // single-profile chunks to fix.
    // Scenario: operator runs remove-missing on a pool that wasn't degraded
    // (e.g., already cleaned up).
    fn maybe_restore_raid1_noop_when_not_degraded() {
        let runner = RestoreRunner::failing_probe(); // should never be called
        let result = maybe_restore_raid1(&runner, &runner.fs(), &mp(), 0, ProgressOutput::Off);
        assert!(result.is_ok(), "should be no-op: {result:?}");
        assert!(
            runner.calls().is_empty(),
            "should not call any commands when pre_op_missing_count == 0"
        );
    }

    #[test]
    // Intent: maybe_restore_raid1 runs soft balance when post-op is healthy
    // with ≥2 devices.
    // Why: this is the core case — clearing the last missing device should
    // restore redundancy for single-profile chunks.
    // Scenario: 3-disk pool had 1 missing, remove-missing clears it, 2 remain.
    fn maybe_restore_raid1_runs_soft_balance() {
        let runner = RestoreRunner::new(0, 2); // post-op: 0 missing, 2 present
        let result = maybe_restore_raid1(&runner, &runner.fs(), &mp(), 1, ProgressOutput::Off);
        assert!(result.is_ok(), "should succeed: {result:?}");
        assert!(
            runner
                .calls()
                .iter()
                .any(|c| matches!(c, CmdRequest::BtrfsBalanceRaid1Soft { .. })),
            "should call BtrfsBalanceRaid1Soft; calls: {:?}",
            runner.calls()
        );
    }

    #[test]
    // Intent: maybe_restore_raid1 does NOT run balance when post-op still has
    // missing devices.
    // Why: running a balance while still degraded would be pointless and could
    // make things worse.
    // Scenario: 4-disk pool had 2 missing, operator removes 1, 1 still missing.
    fn maybe_restore_raid1_skips_when_still_degraded() {
        let runner = RestoreRunner::new(1, 2); // post-op: 1 still missing
        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(maybe_restore_raid1(
                &runner,
                &runner.fs(),
                &mp(),
                2,
                ProgressOutput::Off,
            ));
        });
        let result = result.expect("maybe_restore_raid1 should run");
        assert!(result.is_ok(), "should succeed: {result:?}");
        assert_eq!(
            captured,
            "[skip] pool: rebalance skipped -- redundancy not restored\n"
        );
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| matches!(c, CmdRequest::BtrfsBalanceRaid1Soft { .. })),
            "should NOT call BtrfsBalanceRaid1Soft when still degraded"
        );
    }

    #[test]
    // Intent: maybe_restore_raid1 does NOT run balance when only 1 device remains.
    // Why: can't have RAID1 with 1 device.
    // Scenario: 2-disk pool, 1 missing, remove-missing leaves 1 survivor.
    fn maybe_restore_raid1_skips_single_device() {
        let runner = RestoreRunner::new(0, 1); // post-op: 0 missing, 1 present
        let result = maybe_restore_raid1(&runner, &runner.fs(), &mp(), 1, ProgressOutput::Off);
        assert!(result.is_ok(), "should succeed: {result:?}");
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| matches!(c, CmdRequest::BtrfsBalanceRaid1Soft { .. })),
            "should NOT call BtrfsBalanceRaid1Soft with only 1 device"
        );
    }

    #[test]
    // Intent: maybe_restore_raid1 propagates probe failure as an error.
    // Why: if we can't determine pool state, we should fail rather than silently
    // skip — the caller can decide how to handle it.
    // Scenario: btrfs filesystem show fails after remove-missing.
    fn maybe_restore_raid1_propagates_probe_failure() {
        let runner = RestoreRunner::failing_probe();
        let result = maybe_restore_raid1(&runner, &runner.fs(), &mp(), 1, ProgressOutput::Off);
        assert!(result.is_err(), "should propagate probe failure");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("post-operation pool probe failed"),
            "error should mention probe: {err}"
        );
    }

    fn df_raw(rows: &[(&str, &str)]) -> RawCommandOutput {
        let entries: Vec<String> = rows
            .iter()
            .map(|(bg_type, profile)| {
                format!(
                    r#"{{ "bg-type": "{bg_type}", "bg-profile": "{profile}", "total": 33554432, "used": 16384 }}"#
                )
            })
            .collect();
        RawCommandOutput {
            cmd: "btrfs filesystem df --format json".to_owned(),
            stdout: format!(r#"{{ "filesystem-df": [{}] }}"#, entries.join(", ")),
            stderr: String::new(),
            exit_status: 0,
        }
    }

    fn grow_runner(df: RawCommandOutput) -> MockRunner {
        MockRunner::default()
            .with_output(
                CmdRequest::BtrfsFilesystemDfJson { mount_point: mp() },
                df,
            )
            .with_output(OwedRaid1Balance::RestoreSingle.command(&mp()), ok_raw())
            .with_output(OwedRaid1Balance::Grow.command(&mp()), ok_raw())
    }

    fn balances(runner: &MockRunner) -> Vec<CmdRequest> {
        runner
            .requests()
            .into_iter()
            .filter(|request| {
                matches!(
                    request,
                    CmdRequest::BtrfsBalanceRaid1 { .. } | CmdRequest::BtrfsBalanceRaid1Soft { .. }
                )
            })
            .collect()
    }

    // Intent: Grow runs the soft convert before the hard one when a chunk
    // type holds mixed profiles.
    // Why it exists: a hard convert over both DUP and RAID1 system chunks
    // fails with ENOSPC, so recover's replay of an interrupted 1->2 add
    // failed and the operator had to run recover twice.
    // Scenario: a UPS low-battery shutdown cancels the post-add convert of a
    // 1->2 add; recover replays it on a pool holding System DUP and RAID1.
    #[test]
    fn grow_runs_soft_convert_first_on_mixed_profiles() {
        let runner = grow_runner(df_raw(&[
            ("Data", "single"),
            ("Data", "RAID1"),
            ("Metadata", "RAID1"),
            ("System", "DUP"),
            ("System", "RAID1"),
        ]));
        OwedRaid1Balance::Grow
            .run(&runner, Raid1Host { mount_point: mp() }, ProgressOutput::Off)
            .expect("grow should succeed");
        assert_eq!(
            balances(&runner),
            vec![
                OwedRaid1Balance::RestoreSingle.command(&mp()),
                OwedRaid1Balance::Grow.command(&mp()),
            ]
        );
    }

    // Intent: Grow runs the hard convert alone on a pool with one profile per
    // chunk type.
    // Why it exists: the soft pass is for interrupted converts only; running
    // it on every 1->2 add would rewrite all data twice.
    // Scenario: a fresh 1-disk pool (single data, DUP metadata and system)
    // gains a second disk.
    #[test]
    fn grow_runs_hard_convert_alone_on_uniform_profiles() {
        let runner = grow_runner(df_raw(&[
            ("Data", "single"),
            ("Metadata", "DUP"),
            ("System", "DUP"),
            ("GlobalReserve", "single"),
        ]));
        OwedRaid1Balance::Grow
            .run(&runner, Raid1Host { mount_point: mp() }, ProgressOutput::Off)
            .expect("grow should succeed");
        assert_eq!(
            balances(&runner),
            vec![OwedRaid1Balance::Grow.command(&mp())]
        );
    }

    // Intent: Grow fails closed, with no balance, when the profile probe
    // fails.
    // Why it exists: without the probe a hard convert could walk into the
    // mixed-profile ENOSPC.
    // Scenario: `btrfs filesystem df` exits nonzero during an add.
    #[test]
    fn grow_fails_closed_when_profile_probe_fails() {
        let runner = grow_runner(RawCommandOutput {
            cmd: "btrfs filesystem df --format json".to_owned(),
            stdout: String::new(),
            stderr: "ERROR: mock failure".to_owned(),
            exit_status: 1,
        });
        let err = OwedRaid1Balance::Grow
            .run(&runner, Raid1Host { mount_point: mp() }, ProgressOutput::Off)
            .expect_err("grow should fail closed");
        assert!(
            err.to_string().contains("btrfs filesystem df"),
            "error should name the probe: {err}"
        );
        assert!(balances(&runner).is_empty(), "no balance may run");
    }

    // Intent: pool_can_host_raid1 reports Degraded ahead of TooFewDevices.
    // Why it exists: recover prints the restore skip line only for Degraded,
    // so a 2-disk pool down to one present disk must not read as a whole
    // one-device pool and skip silently.
    // Scenario: one disk of a 2-disk pool is unplugged, leaving one present
    // device and missing_count 1; a whole 1-disk pool has neither.
    #[test]
    fn pool_can_host_raid1_reports_degraded_before_too_few_devices() {
        let degraded = PoolState {
            mounted: true,
            devices: vec![crate::types::PoolDevice {
                mapper: MapperName::from_basename("braid-disk1".into()),
                luks_uuid: canonical_luks_uuid(1),
                devid: Devid::new(1),
                underlying: "/dev/vda".into(),
            }],
            missing_count: 1,
            total_devices: 2,
            fsid: None,
            missing_devids: vec![],
            null_underlying: vec![],
        };
        assert_eq!(
            pool_can_host_raid1(&degraded, &mp()).unwrap_err(),
            Raid1HostRefusal::Degraded
        );
        let whole_single = PoolState {
            missing_count: 0,
            total_devices: 1,
            ..degraded
        };
        assert_eq!(
            pool_can_host_raid1(&whole_single, &mp()).unwrap_err(),
            Raid1HostRefusal::TooFewDevices
        );
    }

    #[test]
    // Intent: balance_error appends a recovery hint when stderr contains ENOSPC.
    // Why it exists: ENOSPC can come from data chunk fragmentation or metadata
    //   pressure; without a hint, users must search for the fix.
    // Scenario: pool is near-full, balance fails with "No space left on device".
    fn balance_error_detects_enospc() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: "ERROR: error during balancing '/mnt/storage': No space left on device"
                .to_owned(),
            exit_status: 1,
        };
        let err = balance_error("btrfs balance to RAID1", &mp(), &result);
        let msg = err.to_string();
        assert!(msg.contains("hint:"), "should contain recovery hint: {msg}");
        assert!(
            msg.contains("btrfs filesystem usage /mnt/storage"),
            "should suggest filesystem usage diagnostics: {msg}"
        );
        assert!(
            msg.contains("btrfs balance start -dusage="),
            "should suggest data-only balance filters: {msg}"
        );
        assert!(
            msg.contains("delete files"),
            "should describe metadata pressure remediation: {msg}"
        );
        assert!(
            msg.contains("/mnt/storage"),
            "should include concrete mount point: {msg}"
        );
        assert!(
            !msg.contains("mconvert") && !msg.contains("musage"),
            "must not recommend metadata balancing: {msg}"
        );
    }

    #[test]
    // Intent: balance_error returns a plain error (no hint) for non-ENOSPC failures.
    // Why: the hint should only appear for ENOSPC, not for unrelated errors.
    // Scenario: balance fails because the filesystem is read-only.
    fn balance_error_no_hint_for_other_failures() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: "ERROR: error during balancing '/mnt/storage': Read-only file system"
                .to_owned(),
            exit_status: 1,
        };
        let err = balance_error("btrfs balance to RAID1", &mp(), &result);
        let msg = err.to_string();
        assert!(
            !msg.contains("hint:"),
            "should NOT contain recovery hint for non-ENOSPC: {msg}"
        );
    }

    #[test]
    // Intent: device_remove_result appends the live-removal recovery hint for
    // the RAID1 min-devices rejection.
    // Why it exists: present-disk remove can hit a kernel fallback that
    // preflight did not predict, and the operator needs the concrete balance
    // and recover sequence rather than raw btrfs stderr.
    // Scenario: `braid remove` asks btrfs to remove a mapper, but the kernel
    // refuses to go below two devices on RAID1.
    fn device_remove_result_live_raid1_min_includes_balance_hint() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: crate::test_fixtures::btrfs_remove_path_error(
                "/dev/mapper/braid-disk2",
                "unable to go below two devices on raid1",
            ),
            exit_status: 1,
        };

        let err = device_remove_result(RemoveContext::Live, &mp(), &result)
            .expect_err("min-devices rejection should return an error")
            .to_string();
        assert!(err.contains("hint:"), "error should include hint: {err}");
        assert!(
            err.contains("dconvert=raid1"),
            "hint should suggest converting data chunks to RAID1: {err}"
        );
        assert!(
            err.contains("braid recover"),
            "hint should clear pending operation first: {err}"
        );
        assert!(
            err.contains("braid remove"),
            "hint should tell operator to retry remove: {err}"
        );
        assert!(
            err.contains("/mnt/storage"),
            "hint should include mount point: {err}"
        );
    }

    #[test]
    // Intent: device_remove_result appends the same live-removal recovery hint
    // for non-RAID1 min-devices variants.
    // Why it exists: the kernel has several BTRFS_ERROR_DEV_RAID*_MIN_NOT_MET
    // messages, and braid should classify the whole family with one stable
    // substring instead of matching only RAID1.
    // Scenario: `braid remove` encounters a stray RAID1C3 chunk that requires
    // more devices than would remain.
    fn device_remove_result_live_raid1c3_min_includes_balance_hint() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: crate::test_fixtures::btrfs_remove_path_error(
                "/dev/mapper/braid-disk2",
                "unable to go below three devices on raid1c3",
            ),
            exit_status: 1,
        };

        let err = device_remove_result(RemoveContext::Live, &mp(), &result)
            .expect_err("min-devices rejection should return an error")
            .to_string();
        assert!(err.contains("hint:"), "error should include hint: {err}");
        assert!(
            err.contains("dconvert=raid1"),
            "hint should suggest converting data chunks to RAID1: {err}"
        );
        assert!(
            err.contains("braid recover"),
            "hint should clear pending operation first: {err}"
        );
        assert!(
            err.contains("braid remove"),
            "hint should tell operator to retry remove: {err}"
        );
    }

    #[test]
    // Intent: device_remove_result appends the missing-device recovery hint
    // for the CLI-reachable non-RAID1 min-devices rejection.
    // Why it exists: a degraded pool cannot lower redundancy while a device is
    // missing, so the missing path must steer toward recovery and replace, not
    // raw btrfs balance.
    // Scenario: `braid remove-missing` hits a leftover RAID1C3 chunk while
    // clearing a missing device slot from a larger pool.
    fn device_remove_result_missing_raid1c3_min_includes_replace_hint() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: crate::test_fixtures::btrfs_remove_devid_error(
                2,
                "unable to go below three devices on raid1c3",
            ),
            exit_status: 1,
        };

        let err = device_remove_result(RemoveContext::Missing, &mp(), &result)
            .expect_err("min-devices rejection should return an error")
            .to_string();
        assert!(err.contains("hint:"), "error should include hint: {err}");
        assert!(
            err.contains(
                "braid replace --old <missing-name> --new <new-name>=/dev/disk/by-id/<...>"
            ),
            "hint should point at missing-device replacement: {err}"
        );
        assert!(
            !err.contains("braid replace --missing-id"),
            "hint must not request replace --missing-id: {err}"
        );
        assert!(
            err.contains("braid recover"),
            "hint should clear pending operation first: {err}"
        );
        assert!(
            !err.contains("dconvert=raid1"),
            "missing hint must not suggest RAID1 conversion: {err}"
        );
        assert!(
            !err.contains("btrfs balance"),
            "missing hint must not suggest balance while degraded: {err}"
        );
    }

    #[test]
    // Intent: device_remove_result returns a plain error for unrelated btrfs
    // device remove failures.
    // Why it exists: the min-devices recovery hint should not be attached to
    // every remove failure, because unrelated failures need different
    // operator action.
    // Scenario: btrfs refuses device removal because the device is busy.
    fn device_remove_result_no_hint_for_unrelated_failure() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: "ERROR: device is busy".to_owned(),
            exit_status: 1,
        };

        let err = device_remove_result(RemoveContext::Live, &mp(), &result)
            .expect_err("non-zero exit status should return an error")
            .to_string();
        assert!(
            !err.contains("hint:"),
            "unrelated failure must not include min-devices hint: {err}"
        );
    }

    #[test]
    // Intent: device_remove_result leaves successful btrfs device remove output
    // as a no-op.
    // Why it exists: the result router should only classify failures; success
    // must pass through without consulting stderr or context.
    // Scenario: btrfs removes the device successfully after braid's preflight
    // and progress handling have already completed.
    fn device_remove_result_ok_passes_through() {
        let result = RawCommandOutput {
            cmd: String::new(),
            stdout: String::new(),
            stderr: String::new(),
            exit_status: 0,
        };

        let outcome = device_remove_result(RemoveContext::Missing, &mp(), &result);
        assert!(outcome.is_ok(), "success should pass through: {outcome:?}");
    }

    #[test]
    // Intent: pool_remove_device wires present-disk removal to the live
    // recovery hint context.
    // Why it exists: the compiler enforces that a context is passed, but only
    // this wrapper-level test catches a swapped Live/Missing value at the
    // public remove boundary.
    // Scenario: `braid remove` fails with the RAID1 min-devices rejection and
    // should point at balance, recover, then retry remove.
    fn pool_remove_device_failure_emits_live_balance_hint() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsDeviceRemove {
                device: "/dev/mapper/braid-disk2".to_owned(),
                mount_point: mp(),
            },
            RawCommandOutput {
                cmd: String::new(),
                stdout: String::new(),
                stderr: crate::test_fixtures::btrfs_remove_path_error(
                    "/dev/mapper/braid-disk2",
                    "unable to go below two devices on raid1",
                ),
                exit_status: 1,
            },
        );

        let err = pool_remove_device(
            &runner,
            "/dev/mapper/braid-disk2",
            &mp(),
            ProgressOutput::Off,
        )
        .expect_err("min-devices rejection should return an error")
        .to_string();
        assert!(
            err.contains("dconvert=raid1"),
            "live hint should suggest RAID1 conversion: {err}"
        );
        assert!(
            err.contains("braid recover"),
            "live hint should clear pending operation first: {err}"
        );
        assert!(
            err.contains("braid remove"),
            "live hint should tell operator to retry remove: {err}"
        );
        assert!(
            !err.contains("braid replace --missing-id"),
            "live hint must not point at missing-device replacement: {err}"
        );
    }

    #[test]
    // Intent: pool_remove_missing_device wires missing-device cleanup to the
    // missing recovery hint context.
    // Why it exists: the compiler enforces that a context is passed, but only
    // this wrapper-level test catches a swapped Live/Missing value at the
    // remove-missing boundary.
    // Scenario: `braid remove-missing` fails on a stray RAID1C3 chunk and
    // should point at recover, then replace the missing device.
    fn pool_remove_missing_device_failure_emits_missing_replace_hint() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsDeviceRemove {
                device: "2".to_owned(),
                mount_point: mp(),
            },
            RawCommandOutput {
                cmd: String::new(),
                stdout: String::new(),
                stderr: crate::test_fixtures::btrfs_remove_devid_error(
                    2,
                    "unable to go below three devices on raid1c3",
                ),
                exit_status: 1,
            },
        );
        let sleeper = FakeSleeper::default();
        let sink = RecordingSink::default();

        let err = pool_remove_missing_device(
            &runner,
            Devid::new(2),
            &mp(),
            ProgressOutput::Off,
            &sleeper,
            &sink,
        )
        .expect_err("min-devices rejection should return an error")
        .to_string();
        assert!(
            err.contains(
                "braid replace --old <missing-name> --new <new-name>=/dev/disk/by-id/<...>"
            ),
            "missing hint should point at replacement: {err}"
        );
        assert!(
            !err.contains("braid replace --missing-id"),
            "missing hint must not request replace --missing-id: {err}"
        );
        assert!(
            err.contains("braid recover"),
            "missing hint should clear pending operation first: {err}"
        );
        assert!(
            !err.contains("dconvert=raid1"),
            "missing hint must not suggest RAID1 conversion: {err}"
        );
        assert!(
            !err.contains("btrfs balance"),
            "missing hint must not suggest balance while degraded: {err}"
        );
    }

    #[test]
    // Intent: pool_replace_device must issue BtrfsReplaceStart with the correct
    // devid, target device, and mount point.
    // Why: the pool layer is the boundary between business logic and shell
    // commands. If the CmdRequest contract breaks, the wrong btrfs command runs.
    // The actual -r flag is enforced in CmdRequest::to_argv() (tested in
    // cmd::tests); this test locks in the CmdRequest plumbing.
    // Scenario: live replace of devid 2 with a new encrypted mapper device.
    fn pool_replace_device_issues_correct_replace_start() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsReplaceStart {
                devid: Devid::new(2),
                target_device: "/dev/mapper/braid-new".to_owned(),
                mount_point: MountPoint::new("/mnt/storage".to_owned()),
            },
            ok_raw(),
        );

        let result = pool_replace_device(
            &runner,
            Devid::new(2),
            "/dev/mapper/braid-new",
            &mp(),
            ProgressOutput::Off,
        );
        assert!(
            result.is_ok(),
            "pool_replace_device should succeed when mock matches: {result:?}"
        );
    }

    #[test]
    // Intent: pool_replace_device must propagate non-zero exit status as an error.
    // Why: if btrfs replace fails (e.g. ENOSPC, device busy), the error must
    // bubble up so callers can handle it.
    // Scenario: replacement fails because the target device is too small.
    fn pool_replace_device_propagates_failure() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsReplaceStart {
                devid: Devid::new(2),
                target_device: "/dev/mapper/braid-new".to_owned(),
                mount_point: MountPoint::new("/mnt/storage".to_owned()),
            },
            RawCommandOutput {
                cmd: String::new(),
                stdout: String::new(),
                stderr: "target device is too small".to_owned(),
                exit_status: 1,
            },
        );

        let result = pool_replace_device(
            &runner,
            Devid::new(2),
            "/dev/mapper/braid-new",
            &mp(),
            ProgressOutput::Off,
        );
        assert!(result.is_err(), "should propagate btrfs replace failure");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("target device is too small"),
            "error should include stderr: {err}"
        );
    }

    #[test]
    // Intent: when `btrfs replace start` is rejected because a scrub is
    // running on the same pool, the surfaced error includes a recovery hint
    // pointing at `btrfs scrub cancel` and the pool's mount point so the
    // operator knows the exact next command to run.
    // Why it exists: scrub is not in btrfs' `exclusive_operation` set, so the
    // `--enqueue` wait braid passes cannot wait it out -- the kernel emits
    // BTRFS_IOCTL_DEV_REPLACE_RESULT_SCRUB_INPROGRESS and upstream's
    // `replace_dev_result2string` (reference/btrfs-progs/cmds/replace.c:50-64)
    // surfaces "scrub is in progress" in the START-ioctl error. Without the
    // hint the operator sees only the raw upstream stderr.
    // Scenario: a `braid-scrub.service` run (or manual `btrfs scrub start`)
    // is in flight when the operator invokes `braid replace`, and the kernel
    // rejects the START ioctl.
    fn pool_replace_device_scrub_in_progress_includes_hint() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsReplaceStart {
                devid: Devid::new(2),
                target_device: "/dev/mapper/braid-new".to_owned(),
                mount_point: MountPoint::new("/mnt/storage".to_owned()),
            },
            RawCommandOutput {
                cmd: String::new(),
                stdout: String::new(),
                stderr: "ERROR: ioctl(DEV_REPLACE_START) failed on \"/mnt/storage\": Operation not permitted, scrub is in progress".to_owned(),
                exit_status: 1,
            },
        );

        let result = pool_replace_device(
            &runner,
            Devid::new(2),
            "/dev/mapper/braid-new",
            &mp(),
            ProgressOutput::Off,
        );
        assert!(result.is_err(), "should propagate btrfs replace failure");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("hint:"), "error should include hint: {err}");
        assert!(err.contains("scrub"), "hint should mention scrub: {err}");
        assert!(
            err.contains("/mnt/storage"),
            "hint should include mount point: {err}"
        );
    }

    #[test]
    // Intent: an unrelated `btrfs replace start` failure must not get the
    // scrub-collision recovery hint.
    // Why it exists: the helper classifies on a single substring; this test
    // locks in the negative path so a future broadening of the classifier
    // (or a typo'd substring match) cannot silently misroute every replace
    // failure into the scrub recovery hint.
    // Scenario: target device is too small -- a wholly different rejection
    // path that has nothing to do with scrub.
    fn pool_replace_device_no_hint_for_unrelated_failure() {
        let runner = MockRunner::default().with_output(
            CmdRequest::BtrfsReplaceStart {
                devid: Devid::new(2),
                target_device: "/dev/mapper/braid-new".to_owned(),
                mount_point: MountPoint::new("/mnt/storage".to_owned()),
            },
            RawCommandOutput {
                cmd: String::new(),
                stdout: String::new(),
                stderr: "target device is too small".to_owned(),
                exit_status: 1,
            },
        );

        let result = pool_replace_device(
            &runner,
            Devid::new(2),
            "/dev/mapper/braid-new",
            &mp(),
            ProgressOutput::Off,
        );
        assert!(result.is_err(), "should propagate btrfs replace failure");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("target device is too small"),
            "error should include stderr: {err}"
        );
        assert!(
            !err.contains("hint:"),
            "unrelated failure must not include scrub hint: {err}"
        );
    }

    // ----- validate_pool_topology helper-level tests --------------------

    /// Build a planner identity snapshot for a healthy 3-disk pool
    /// {braid-disk1, braid-disk2, braid-disk3}.
    fn three_disk_expected_identities() -> BTreeMap<MapperName, DeviceIdentity> {
        let mut m = BTreeMap::new();
        for i in 1..=3u64 {
            let name = DiskName::parse(&format!("disk{i}")).expect("valid synthetic disk name");
            m.insert(
                mapper_name(&name),
                DeviceIdentity {
                    devid: Devid::new(i),
                    luks_uuid: LuksUuid::parse(&format!(
                        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                        i as u32, i as u16, i as u16, i as u16, i
                    ))
                    .expect("valid fixture UUID"),
                },
            );
        }
        m
    }

    /// Custom runner that emits a configurable `btrfs filesystem show`
    /// output and the matching `cryptsetup status` answers; `fs()` serves
    /// the matching dm identities so probe_pool returns the topology under
    /// test.
    #[derive(Clone)]
    struct ValidateProbeRunner {
        show_stdout: String,
        // mapper -> underlying device path (or "(null)" for null-underlying)
        statuses: std::collections::HashMap<String, String>,
        // mapper -> LUKS UUID its dm UUID records
        dm_uuids: std::collections::HashMap<String, String>,
    }

    impl ValidateProbeRunner {
        fn fs(&self) -> RestoreFs {
            RestoreFs {
                dm: self
                    .dm_uuids
                    .iter()
                    .fold(MockDmTable::default(), |table, (mapper, uuid)| {
                        table.with_luks(mapper, uuid)
                    }),
            }
        }
    }

    impl CommandRunner for ValidateProbeRunner {
        fn run(&self, request: &CmdRequest) -> Result<RawCommandOutput, CmdError> {
            match request {
                CmdRequest::BtrfsFilesystemShow { .. } => Ok(RawCommandOutput {
                    cmd: String::new(),
                    stdout: self.show_stdout.clone(),
                    stderr: String::new(),
                    exit_status: 0,
                }),
                CmdRequest::CryptsetupStatus { mapper } => {
                    let device = self
                        .statuses
                        .get(mapper.as_str())
                        .cloned()
                        .unwrap_or_else(|| format!("/dev/sd{mapper}"));
                    Ok(RawCommandOutput {
                        cmd: String::new(),
                        stdout: format!(
                            "{mapper} is active and is in use.\n  type:    LUKS2\n  device:  {device}\n  mode:    read/write\n"
                        ),
                        stderr: String::new(),
                        exit_status: 0,
                    })
                }
                _ => Err(CmdError::MissingMock),
            }
        }

        fn run_with_stdin(
            &self,
            request: &CmdRequest,
            _stdin: &[u8],
        ) -> Result<RawCommandOutput, CmdError> {
            self.run(request)
        }
    }

    fn make_show(rows: &[(u64, &str)]) -> String {
        let mut s = String::from("Label: none  uuid: cc86845b-aec3-408e-bef5-553affc1f2b1\n");
        s.push_str(&format!(
            "\tTotal devices {} FS bytes used 16.17MiB\n",
            rows.len()
        ));
        for (devid, mapper) in rows {
            s.push_str(&format!(
                "\tdevid    {devid} size 496.00MiB used 121.56MiB path /dev/mapper/{mapper}\n"
            ));
        }
        s
    }

    fn three_disk_runner() -> ValidateProbeRunner {
        let show = make_show(&[(1, "braid-disk1"), (2, "braid-disk2"), (3, "braid-disk3")]);
        let mut statuses = std::collections::HashMap::new();
        let mut dm_uuids = std::collections::HashMap::new();
        for i in 1..=3u64 {
            let mapper = format!("braid-disk{i}");
            statuses.insert(mapper.clone(), format!("/dev/sd{i}"));
            dm_uuids.insert(
                mapper,
                format!(
                    "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                    i as u32, i as u16, i as u16, i as u16, i
                ),
            );
        }
        ValidateProbeRunner {
            show_stdout: show,
            statuses,
            dm_uuids,
        }
    }

    /* Intent: validate_pool_topology returns Ok when the live pool exactly
     * matches the planner's identity snapshot.
     * Why: regression guard for the happy path; a defect that flips the
     * equality direction or skips the missing-count check breaks here.
     * Scenario: a stable 3-disk pool between plan and execute.
     */
    #[test]
    fn validate_pool_topology_ok_on_exact_match() {
        let runner = three_disk_runner();
        let expected = three_disk_expected_identities();
        let result = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected);
        assert!(result.is_ok(), "exact match must return Ok: {result:?}");
    }

    /* Intent: validate_pool_topology flags target-absent drift (plain).
     * Why: pre-fix, an absent target was caught by the in-helper guard;
     * the new helper must continue catching it before any mutation.
     * Scenario: between plan and execute, the target's row dropped out
     * of `btrfs filesystem show` (not null-underlying, just gone).
     */
    #[test]
    fn validate_pool_topology_target_absent_plain() {
        let show = make_show(&[(1, "braid-disk1"), (3, "braid-disk3")]);
        let mut runner = three_disk_runner();
        runner.show_stdout = show;
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("target absence must surface drift");
        assert!(!drift.target_present);
        assert!(!drift.target_null_underlying);
        assert!(!drift.is_target_hot_unplug());
        assert!(drift.detail().contains("braid-disk2"));
    }

    /* Intent: validate_pool_topology classifies target hot-unplug.
     * Why: replaces the old in-helper classifier so callers can route
     * to the richer remediation without re-probing.
     * Scenario: the target's underlying SCSI device hot-unplugged,
     * leaving cryptsetup reporting `device: (null)`.
     */
    #[test]
    fn validate_pool_topology_target_hot_unplug() {
        // The mapper still appears in `btrfs filesystem show` (the dm-crypt
        // node is open) but cryptsetup reports `device: (null)`. probe_pool
        // sorts it into null_underlying and excludes it from devices.
        let mut runner = three_disk_runner();
        runner
            .statuses
            .insert("braid-disk2".into(), "(null)".into());
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("null-underlying must surface drift");
        assert!(drift.is_target_hot_unplug(), "must classify as hot-unplug");
        assert_eq!(drift.observed_null_underlying_devids, vec![Devid::new(2)]);
        assert!(drift.observed_missing_devids.is_empty());
        let detail = drift.detail();
        assert!(
            detail.contains("null-underlying") || detail.contains("device: (null)"),
            "detail must mention null-underlying / hot-unplug: {detail}"
        );
    }

    /* Intent: validate_pool_topology flags non-target MISSING drift.
     * Why: a non-target disk going MISSING would otherwise pass the old
     * cardinality-only check; the new helper rejects it before mutation.
     * Scenario: a third disk goes MISSING while the target is still
     * present, between plan and execute.
     */
    #[test]
    fn validate_pool_topology_non_target_missing() {
        // Drop disk3 from `btrfs filesystem show` and replace it with a
        // MISSING sentinel row. probe_pool reports it as missing_count > 0.
        let mut s = String::from("Label: none  uuid: cc86845b-aec3-408e-bef5-553affc1f2b1\n");
        s.push_str("\tTotal devices 3 FS bytes used 16.17MiB\n");
        s.push_str("\tdevid    1 size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk1\n");
        s.push_str("\tdevid    2 size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk2\n");
        s.push_str("\t*** Some devices missing\n");
        let mut runner = three_disk_runner();
        runner.show_stdout = s;
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("non-target MISSING must surface drift");
        assert!(drift.target_present, "target must still be present");
        assert!(drift.observed_missing_count >= 1);
        let detail = drift.detail();
        assert!(detail.contains("MISSING") || detail.contains("missing"));
    }

    /* Intent: validate_pool_topology flags an extra mapper (4th disk
     * auto-unlocked between plan and execute).
     * Why: BTreeMap equality flips on the extra key; the helper must
     * surface that the observed set is larger than expected.
     * Scenario: a fourth disk auto-unlocked between plan and execute,
     * flipping a 3->2 plan into an unwanted balance against a 4-disk pool.
     */
    #[test]
    fn validate_pool_topology_device_count_grew() {
        let show = make_show(&[
            (1, "braid-disk1"),
            (2, "braid-disk2"),
            (3, "braid-disk3"),
            (4, "braid-disk4"),
        ]);
        let mut runner = three_disk_runner();
        runner.show_stdout = show;
        runner
            .statuses
            .insert("braid-disk4".into(), "/dev/sd4".into());
        runner.dm_uuids.insert(
            "braid-disk4".into(),
            "44444444-4444-4444-4444-444444444444".into(),
        );
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("extra disk must surface drift");
        assert!(drift.target_present);
        assert_eq!(drift.observed_missing_count, 0);
        assert!(drift.detail().contains("braid-disk4"));
    }

    /* Intent: validate_pool_topology flags same-mapper identity drift
     * (devid or luks_uuid differs for the same mapper name).
     * Why: a BTreeSet<MapperName> comparison would have missed this;
     * BTreeMap<MapperName, DeviceIdentity> catches it on value equality.
     * Scenario: operator ran `cryptsetup close` + `cryptsetup open` on a
     * different LUKS device under the same braid- mapper name between
     * plan and execute, flipping devid and luks_uuid for that mapper.
     */
    #[test]
    fn validate_pool_topology_same_mapper_replacement() {
        // disk3's devid is now 99 with a different luks_uuid.
        let show = make_show(&[(1, "braid-disk1"), (2, "braid-disk2"), (99, "braid-disk3")]);
        let mut runner = three_disk_runner();
        runner.show_stdout = show;
        runner.dm_uuids.insert(
            "braid-disk3".into(),
            "deadbeef-dead-beef-dead-beefdeadbeef".into(),
        );
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("same-mapper replacement must surface drift");
        assert!(drift.target_present);
        let detail = drift.detail();
        assert!(detail.contains("braid-disk3"), "detail: {detail}");
        assert!(
            detail.contains("identity changed") || detail.contains("devid"),
            "detail must signal identity drift: {detail}"
        );
    }

    /* Intent: validate_pool_topology flags same-count survivor swap
     * (one mapper added, one removed between plan and execute).
     * Why: a cardinality-only check would have missed this; the helper
     * must detect mapper-set drift even when count stays the same.
     * Scenario: disk3 was unplugged AND disk4 plugged in (and auto-
     * unlocked) between plan and execute -- 3 mappers, both not the
     * target, but the planner's identity map is now wrong.
     */
    #[test]
    fn validate_pool_topology_same_count_swap() {
        let show = make_show(&[(1, "braid-disk1"), (2, "braid-disk2"), (4, "braid-disk4")]);
        let mut runner = three_disk_runner();
        runner.show_stdout = show;
        runner
            .statuses
            .insert("braid-disk4".into(), "/dev/sd4".into());
        runner.dm_uuids.insert(
            "braid-disk4".into(),
            "44444444-4444-4444-4444-444444444444".into(),
        );
        let expected = three_disk_expected_identities();
        let drift = validate_pool_topology(&runner, &runner.fs(), &mp(), "braid-disk2", &expected)
            .expect_err("same-count swap must surface drift");
        let detail = drift.detail();
        assert!(
            detail.contains("braid-disk3"),
            "missing key in detail: {detail}"
        );
        assert!(
            detail.contains("braid-disk4"),
            "added key in detail: {detail}"
        );
    }
}
