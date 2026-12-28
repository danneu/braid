use crate::cmd::{CommandRunner, Step};
use crate::config::Config;
use crate::filesystem::Filesystem;
use crate::membership::{self, PoolMembership};
use crate::mount::{self, MountError, OpenPlan, ProbeEvent};
use crate::preflight;
use crate::preview::{self, PerDiskStyle, PlanFailure, Preview, PreviewNote};
use crate::probe;
use crate::state_paths::StatePaths;
use crate::status_tag::color_enabled_for_stderr;
use std::path::Path;

/// Errors surfaced by `braid unlock` planning and execution. Two shapes only:
/// `Mount` delegates every probe/open/mount/credential failure to its typed
/// `MountError` source (whose `DegradedRefused` arm `main.rs` matches to set
/// exit code 2); `PendingOperation` carries the canonical recovery-mode message
/// from `preflight::check_no_pending_operation`, shared verbatim with
/// add/remove/replace/discover (ADR 017) so unlock refuses an interrupted
/// operation in the same words.
#[derive(Debug, thiserror::Error)]
pub enum UnlockError {
    #[error("{0}")]
    Mount(#[from] MountError),
    /// Pending-operation journal is present or unreadable; message forwarded
    /// from `preflight::check_no_pending_operation`. Mirrors
    /// `discover::DiscoverWriteError::PendingOperation`.
    #[error("{0}")]
    PendingOperation(String),
}

pub struct UnlockParams<'a> {
    pub config: &'a Config,
    pub membership: &'a PoolMembership,
    pub paths: &'a StatePaths,
    pub passphrase_stdin: bool,
    pub passphrase_file: Option<&'a Path>,
    pub key_file: Option<&'a Path>,
    pub allow_degraded: bool,
    pub dry_run: bool,
    /// Sleeper seam for transient mapper-close cleanup retries so tests
    /// can pin retry behavior without real wall-clock sleeps.
    pub sleeper: &'a dyn crate::progress::Sleeper,
    /// Seam for resolving by-id paths and mapper backings during probe
    /// and already-open unlock checks.
    pub backing_path_resolver: &'a dyn crate::luks::BackingPathResolver,
}

/// Dry-run preview source of truth for `braid unlock` plus the execute
/// inputs pre-computed during planning. `notes` + `steps` are both
/// rendered by `preview()`; `execute()` renders `notes` to stderr with
/// `PerDiskStyle::Bracketed` before any mutation, preserving today's "probe
/// context then work" real-run sequence.
///
/// `open_plan` is `None` when the pool was already mounted at probe
/// time. `notes` still carries the `AlreadyMounted` Info note in that
/// case so `preview()` and `execute()` both surface it.
#[derive(Debug)]
pub struct UnlockPlan {
    pub notes: Vec<PreviewNote>,
    pub steps: Vec<Step>,
    pub open_plan: Option<OpenPlan>,
}

impl UnlockPlan {
    pub fn preview(&self) -> Preview {
        Preview {
            notes: self.notes.clone(),
            steps: self.steps.clone(),
        }
    }

    pub fn execute<R: CommandRunner, F: Filesystem + ?Sized>(
        self,
        runner: &R,
        fs: &F,
        params: &UnlockParams<'_>,
    ) -> Result<(), UnlockError> {
        // Render accumulated probe notes to stderr before any mutation.
        // In the already-mounted case this emits the "pool already
        // mounted at <mp>" Info note (byte-identical to today's
        // `print_probe_events` output for that event).
        preview::emit_notes_to_stderr(&self.notes, PerDiskStyle::Bracketed);

        let Some(plan) = self.open_plan else {
            // Pool was already mounted (plan_open_pool returned None).
            return Ok(());
        };

        // Contract:
        // - Pure operator command: bring the pool online from authoritative state.
        // - Membership comes from pool.json; unlock never mutates membership
        //   topology and never creates or repairs invalid/missing membership.
        // - Probe only configured members, open what is available, and mount the pool.
        // - Refuse degraded mounts unless --allow-degraded is explicit.
        // - After a successful mount, pool.json enrichment fields (devid,
        //   added_at) are refreshed best-effort, but correctness never
        //   depends on that write.

        // Unlock-specific gate: only resolve a credential if there is
        // something to unlock. Preserves the "no prompt when every
        // mapper is already open" UX rule that used to live inside
        // open_and_mount_pool. Pinned by
        // cmd_unlock_skips_credential_resolution_when_nothing_to_unlock.
        if plan.to_unlock.is_empty() {
            mount::execute_mount_only(runner, fs, params.config, &plan)?;
        } else {
            let credential = crate::credential::resolve_credential(
                params.passphrase_stdin,
                params.passphrase_file,
                params.key_file,
            )
            .map_err(MountError::from)?;
            match mount::execute_unlock_and_mount(
                runner,
                fs,
                params.config,
                &plan,
                params.backing_path_resolver,
                &credential,
            ) {
                Ok(_) => {}
                Err(failure) => {
                    let _ = mount::close_opened_mappers(
                        runner,
                        params.sleeper,
                        fs,
                        &failure.opened_mappers,
                        color_enabled_for_stderr(),
                    );
                    return Err(failure.error.into());
                }
            }
        }

        let mount_point = params.config.mount_point();

        // Enrich pool.json with live metadata (devid, added_at) from a
        // fresh pool probe, best-effort: correctness never depends on it
        // (see the contract above). The in-memory membership clone is
        // authoritative here because the Rust dispatch holds the pool
        // flock for unlock's lifetime. Neither arm converts the
        // already-completed mount into a failure:
        //   * Ok  -- enrich the UUID-matched members and save. A raced
        //            probe (mounted: false, no pool devices) makes
        //            enrich_from_pool_state a no-op; a save failure only
        //            warns (add/replace `?`-fail here, but unlock's pool
        //            is already online).
        //   * Err -- warn and leave pool.json unrewritten (e.g. a parser
        //            drift in `btrfs filesystem show`).
        // Pinned by unlock_tolerates_post_mount_probe_mounted_false,
        // unlock_tolerates_post_mount_save_membership_failure,
        // unlock_warns_when_post_mount_probe_errors, and
        // unlock_tolerates_post_mount_probe_err.
        match probe::probe_pool(runner, fs, mount_point) {
            Ok(pool_after) => {
                let mut enriched = params.membership.clone();
                membership::enrich_from_pool_state(&mut enriched, &pool_after);
                if let Err(e) = membership::save_membership(&enriched, params.paths) {
                    crate::status_tag::emit_status(&format!(
                        "Warning: failed to save enriched membership: {e}\n"
                    ));
                }
            }
            Err(e) => crate::status_tag::emit_status(&format!(
                "Warning: failed to probe pool for metadata refresh: {e}\n"
            )),
        }

        // Best-effort: warn if a paused balance was found on mount. skip_balance
        // prevents the kernel from resuming it silently, but the user should know
        // so they can resume or cancel explicitly. Route through the canonical
        // status seam so this matches the sibling enrichment warnings.
        if let Some(warning) = crate::status::paused_balance_warning(runner, mount_point) {
            crate::status_tag::emit_status(&warning);
        }

        Ok(())
    }
}

/// Plan a `braid unlock` run. Owns everything above today's `--dry-run`
/// gate: the pending-op residual guard (dispatch's recovery gate,
/// `cli/src/main.rs#check_recovery_gate`, refuses first),
/// `mount::plan_open_pool`, conversion of every `ProbeEvent` to a
/// `PreviewNote`, and `compile_open_steps` when an `OpenPlan` is
/// produced. On success, accumulated probe notes live
/// on `plan.notes` (the single render source for both preview and
/// execute). On failure, notes move to `PlanFailure::notes` so the caller
/// can render them to stderr before the error.
pub fn plan_unlock<R: CommandRunner, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    params: &UnlockParams<'_>,
) -> Result<UnlockPlan, PlanFailure<UnlockError>> {
    // `plan_add` also runs `cli/src/add.rs#decide_add_pool_target` here;
    // unlock skips it because unlock never mutates pool.json membership
    // topology. Execute may refresh runtime metadata
    // (devid, added_at) after mount, but the set of members is
    // authoritative on entry. See the "Contract:" block in
    // `UnlockPlan::execute`.
    if let Err(msg) = preflight::check_no_pending_operation(params.paths) {
        return Err(PlanFailure::empty(UnlockError::PendingOperation(msg)));
    }

    let report = mount::plan_open_pool(
        runner,
        fs,
        &mount::PlanOpenPoolParams {
            config: params.config,
            paths: params.paths,
            membership: params.membership,
            backing_path_resolver: params.backing_path_resolver,
            allow_degraded: params.allow_degraded,
            command_hint: "unlock",
        },
    );
    let notes: Vec<PreviewNote> = report
        .events
        .iter()
        .map(ProbeEvent::to_preview_note)
        .collect();

    match report.result {
        Ok(open_plan) => {
            let steps = match &open_plan {
                Some(op) => {
                    mount::compile_open_steps(op, params.config.mount_point(), params.key_file)
                }
                None => Vec::new(),
            };
            Ok(UnlockPlan {
                notes,
                steps,
                open_plan,
            })
        }
        Err(e) => Err(PlanFailure::with_notes(notes, UnlockError::Mount(e))),
    }
}

/// Plan-then-execute LUKS open and pool mount; dry-run renders the plan.
/// Probe notes render before any mutation, and credential resolution is skipped
/// when every required mapper is already open.
pub fn cmd_unlock<R: CommandRunner, F: Filesystem + ?Sized>(
    runner: &R,
    fs: &F,
    params: &UnlockParams<'_>,
) -> Result<(), UnlockError> {
    let plan = match plan_unlock(runner, fs, params) {
        Ok(p) => p,
        Err(PlanFailure { notes, error }) => {
            // Preserved-context failure: accumulated probe notes render
            // to stderr before the error, mirroring today's
            // `print_probe_events` + `?` sequence.
            preview::emit_notes_to_stderr(&notes, PerDiskStyle::Bracketed);
            return Err(error);
        }
    };

    if params.dry_run {
        plan.preview().print_colored();
        return Ok(());
    }

    plan.execute(runner, fs, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::{CmdRequest, MockRunner, RawCommandOutput};
    use crate::mapper_close::{CLOSE_RETRY_ATTEMPTS, CLOSE_RETRY_DELAY};
    use crate::mount::MountError;
    use crate::preview::NoteLevel;
    use crate::test_fixtures::{
        MOUNT_TEST_PASSPHRASE_BYTES, RecordingSleeper, base_two_disk_runner,
        err_raw as unlock_err_raw, isolated_paths, luks_uuid_ok, mount_fs, ok_raw as unlock_ok_raw,
        test_config, test_passphrase_fail, three_disk_membership as unlock_three_disk_membership,
        two_disk_membership, unlock_btrfs_balance_status_idle, unlock_btrfs_balance_status_paused,
        unlock_btrfs_device_scan_ok, unlock_luks_uuid_not_luks, unlock_passphrase_file,
        unlock_storage_fs, unlock_with_mount_degraded_ok, unlock_with_mount_ok,
        unlock_with_open_mapper_ok, unlock_with_test_passphrase_ok, unlock_with_three_mappers_open,
    };
    use crate::types::MapperName;
    use crate::types::MountPoint;

    // Intent: a bricked LUKS header (PresentNotLuks) on a known pool member
    //   must trigger a degraded mount when --allow-degraded is passed.
    // Why it exists: a regression that picks plain Mount over MountWithOptions
    //   would mount without the degraded flag and turn a recoverable missing
    //   member into a hard failure.
    // Scenario: 3-disk RAID1, disk3's LUKS header is zeroed. Probe sees disk3
    //   as PresentNotLuks; the surviving two disks unlock normally; Mount must
    //   use `-o degraded`.
    #[test]
    fn unlock_bricked_disk_uses_degraded_mount() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = unlock_luks_uuid_not_luks("/dev/disk/by-id/virtio-disk3");
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);

        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2"]);
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner = runner.with_output(scan_req, scan_out);
        let runner = unlock_with_mount_degraded_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);
        let tmp = unlock_passphrase_file();

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(tmp.path()),
                key_file: None,
                allow_degraded: true,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        // If the code incorrectly uses Mount instead of MountWithOptions,
        // MockRunner returns MissingMock -- the test fails.
        result.expect("unlock with bricked disk should use degraded mount and succeed");
    }

    // Intent: a bricked LUKS header on a known pool member must refuse a
    //   degraded mount when --allow-degraded is not passed.
    // Why it exists: degraded operation must stay explicit so users do not
    //   unknowingly mount a pool with a missing member.
    // Scenario: same topology as unlock_bricked_disk_uses_degraded_mount, but
    //   without the flag. The error must tell the user how to proceed.
    #[test]
    fn unlock_bricked_disk_refuses_without_flag() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = unlock_luks_uuid_not_luks("/dev/disk/by-id/virtio-disk3");
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();

        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck { path: mp.into() },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2"]);
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2")
                .with_output(scan_req, scan_out);
        // No mount mock -- should never reach mount.
        let tmp = unlock_passphrase_file();

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(tmp.path()),
                key_file: None,
                allow_degraded: false,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        let err = result.expect_err("should refuse degraded mount without --allow-degraded");
        assert!(
            matches!(&err, UnlockError::Mount(MountError::DegradedRefused(_))),
            "expected DegradedRefused, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("refusing to mount degraded"),
            "error should mention refusal, got: {msg}"
        );
        assert!(
            msg.contains("--allow-degraded"),
            "error should hint at the flag, got: {msg}"
        );
    }

    // Intent: passphrase mismatch on a non-first disk must identify the
    //   failing disk.
    // Why it exists: when the single-passphrase invariant is violated by
    //   external LUKS manipulation, the error must not degrade into a generic
    //   "Wrong passphrase?" message.
    // Scenario: 2-disk RAID1 where someone changed disk2's passphrase outside
    //   braid. `braid unlock` verifies against disk1, then fails on disk2.
    #[test]
    fn passphrase_mismatch_names_failing_disk() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);

        let (fail_req, fail_out) = test_passphrase_fail("/dev/disk/by-id/virtio-disk2");
        let runner = base_two_disk_runner()
            .with_output_stdin(fail_req, MOUNT_TEST_PASSPHRASE_BYTES.to_vec(), fail_out)
            .with_output(
                CmdRequest::CryptsetupIsLuks {
                    device: "/dev/disk/by-id/virtio-disk2".into(),
                },
                unlock_ok_raw("cryptsetup isLuks"),
            );
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1")
                .with_output_stdin(
                    CmdRequest::CryptsetupLuksOpen {
                        device: "/dev/disk/by-id/virtio-disk2".into(),
                        mapper: MapperName::from_basename("braid-disk2".into()),
                    },
                    MOUNT_TEST_PASSPHRASE_BYTES.to_vec(),
                    unlock_err_raw(
                        "cryptsetup open",
                        2,
                        "No key available with this passphrase.",
                    ),
                );
        let tmp = unlock_passphrase_file();

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(tmp.path()),
                key_file: None,
                allow_degraded: false,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        let err = result.expect_err("should fail when disk2 rejects passphrase");
        let msg = err.to_string();
        assert!(
            msg.contains("disk2"),
            "error should name the failing disk, got: {msg}"
        );
        assert!(
            !msg.contains("disk1"),
            "preflight rejection should not report disk1 as the verification disk, got: {msg}"
        );
        assert!(
            !msg.contains("Wrong passphrase?"),
            "error should not say 'Wrong passphrase?', got: {msg}"
        );
    }

    // Intent: unlock reports the original post-open mount failure even if
    //   best-effort cleanup also fails, and cleanup retry sleeps use the
    //   injected sleeper seam.
    // Why it exists: a cleanup regression must not replace the primary user
    //   action failure with a secondary `cryptsetup close` error.
    // Scenario: two disks open successfully, mount fails, and one mapper stays
    //   busy through cleanup retries.
    #[test]
    fn cmd_unlock_preserves_mount_error_when_cleanup_close_fails() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let sleeper = RecordingSleeper::default();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/mapper/braid-disk1",
            "/dev/mapper/braid-disk2",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let runner = base_two_disk_runner();
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2")
                .with_output(scan_req, scan_out)
                .with_output(
                    CmdRequest::Mount {
                        device: "/dev/mapper/braid-disk1".into(),
                        mount_point: mp,
                    },
                    unlock_err_raw("mount", 32, "wrong fs type"),
                )
                .with_output(
                    CmdRequest::BtrfsDeviceScanForget {
                        devices: vec![
                            "/dev/mapper/braid-disk1".into(),
                            "/dev/mapper/braid-disk2".into(),
                        ],
                    },
                    unlock_ok_raw("btrfs device scan --forget"),
                )
                .with_output(
                    CmdRequest::CryptsetupClose {
                        mapper: MapperName::from_basename("braid-disk1".into()),
                    },
                    unlock_err_raw("cryptsetup close", 5, "busy"),
                )
                .with_output(
                    CmdRequest::CryptsetupClose {
                        mapper: MapperName::from_basename("braid-disk2".into()),
                    },
                    unlock_ok_raw("cryptsetup close"),
                );
        let tmp = unlock_passphrase_file();

        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(cmd_unlock(
                &runner,
                &fs,
                &UnlockParams {
                    config: &config,
                    membership: &membership,
                    paths: &sp,
                    passphrase_stdin: false,
                    passphrase_file: Some(tmp.path()),
                    key_file: None,
                    allow_degraded: false,
                    dry_run: false,
                    sleeper: &sleeper,
                    backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(
                    ),
                },
            ));
        });
        let err = result
            .expect("cmd_unlock should run")
            .expect_err("mount failure should fail unlock");

        match &err {
            UnlockError::Mount(MountError::MountFailed(msg)) => {
                assert!(
                    msg.contains("mount failed (exit 32): wrong fs type"),
                    "primary error should remain the mount failure, got: {msg}"
                );
                assert!(
                    msg.contains("sudo journalctl -k -b --since '5 minutes ago' --grep BTRFS"),
                    "missing kernel log hint: {msg}"
                );
            }
            other => panic!("expected mount failure, got: {other:?}"),
        }
        assert!(
            captured.contains("cleanup failed: one or more LUKS mappers opened by this command"),
            "cleanup failure guidance should be emitted, got: {captured:?}"
        );
        assert_eq!(
            sleeper.calls(),
            vec![CLOSE_RETRY_DELAY; (CLOSE_RETRY_ATTEMPTS - 1) as usize],
            "cleanup close retry sleeps must use the injected sleeper"
        );
        assert!(
            runner.requests().iter().any(|r| matches!(
                r,
                CmdRequest::CryptsetupClose {
                    mapper
                } if mapper.as_str() == "braid-disk2"
            )),
            "cleanup should keep closing later mappers after the busy close"
        );
    }

    // Intent: the unlock_btrfs_balance_status_paused fixture body is the
    //   bytes that classify as Paused through the same parser and warning
    //   renderer cmd_unlock takes post-mount.
    // Why it exists: unlock_warns_on_paused_balance captures only the header
    //   substring, so this test pins the exact full warning block including
    //   resume/cancel commands and formatting.
    // Scenario: feed the fixture output through status::paused_balance_warning;
    //   expect the exact production warning text.
    #[test]
    fn unlock_btrfs_balance_status_paused_classifies_as_paused() {
        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (req, out) = unlock_btrfs_balance_status_paused(&mp);
        let runner = MockRunner::default().with_output(req, out);

        let expected = concat!(
            "\n",
            "  paused balance detected -- will not auto-resume\n",
            "    resume:  btrfs balance resume /mnt/storage\n",
            "    cancel:  btrfs balance cancel /mnt/storage\n",
        );
        assert_eq!(
            crate::status::paused_balance_warning(&runner, &mp),
            Some(expected.to_owned())
        );
    }

    // Intent: when a paused balance is detected after mount, unlock must still
    //   return Ok(()); the warning is informational, not an error.
    // Why it exists: the post-mount balance check must not accidentally convert
    //   an informational warning into a failure that breaks auto-unlock.
    // Scenario: 3-disk RAID1, all healthy. A balance was paused before lock; on
    //   re-unlock, skip_balance prevents kernel auto-resume and unlock succeeds.
    #[test]
    fn unlock_warns_on_paused_balance() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk3",
            "33333333-3333-3333-3333-333333333333",
        );
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_paused(&mp);
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
                "/dev/disk/by-id/virtio-disk3",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2", "braid-disk3"]);
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk3");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk3", "braid-disk3");
        let runner = runner.with_output(scan_req, scan_out);
        let runner = unlock_with_mount_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);
        let tmp = unlock_passphrase_file();

        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(cmd_unlock(
                &runner,
                &fs,
                &UnlockParams {
                    config: &config,
                    membership: &membership,
                    paths: &sp,
                    passphrase_stdin: false,
                    passphrase_file: Some(tmp.path()),
                    key_file: None,
                    allow_degraded: false,
                    dry_run: false,
                    sleeper: &crate::progress::NoopSleeper,
                    backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(
                    ),
                },
            ));
        });

        // The paused balance warning must not cause unlock to fail.
        result
            .expect("cmd_unlock should run")
            .expect("unlock should succeed even with paused balance");
        assert!(
            captured.contains("paused balance detected -- will not auto-resume"),
            "expected paused-balance warning on stderr, got: {captured:?}"
        );
    }

    // Intent: dry-run success for two closed disks pins the full positional
    //   chain: probe note disk1 < probe note disk2 < LUKS open disk1 <
    //   LUKS open disk2 < btrfs device scan < mount.
    // Why it exists: a regression that drops probe notes, drops steps, or swaps
    //   their order would break the probe-context-before-steps contract.
    // Scenario: 2-disk pool, both present and closed, `--dry-run`.
    #[test]
    fn plan_unlock_dry_run_render_2_closed_disks() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);
        let runner = base_two_disk_runner();

        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: None,
            allow_degraded: false,
            dry_run: true,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let rendered = plan_unlock(&runner, &fs, &params)
            .expect("plan_unlock should succeed on 2-disk closed pool")
            .preview()
            .render();

        let pos = |needle: &str| {
            rendered
                .find(needle)
                .unwrap_or_else(|| panic!("expected {needle:?} in render, got: {rendered:?}"))
        };

        let p_note1 = pos("[ok]   disk disk1: found\n");
        let p_note2 = pos("[ok]   disk disk2: found\n");
        let p_open1 = pos("LUKS open /dev/disk/by-id/virtio-disk1");
        let p_open2 = pos("LUKS open /dev/disk/by-id/virtio-disk2");
        let p_scan = pos("btrfs device scan");
        let p_mount = pos("mount -> /mnt/storage");

        assert!(
            p_note1 < p_note2
                && p_note2 < p_open1
                && p_open1 < p_open2
                && p_open2 < p_scan
                && p_scan < p_mount,
            "preview chain notes < opens < scan < mount must hold; got: {rendered:?}",
        );
    }

    // Intent: with `--key-file <path>`, dry-run preview emits the keyfile
    //   cryptsetup invocation (not passphrase-via-stdin) and pins the same
    //   positional chain: probe notes < LUKS opens < scan < mount.
    // Why it exists: `compile_open_steps` is the only place the keyfile dry-run
    //   branch is rendered, so the preview needs a direct assertion.
    // Scenario: auto-unlock user runs `braid unlock --key-file
    //   /run/keys/braid.key --dry-run` against a 2-disk closed pool.
    #[test]
    fn plan_unlock_dry_run_render_2_closed_disks_with_key_file() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);
        let runner = base_two_disk_runner();

        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: Some(Path::new("/run/keys/braid.key")),
            allow_degraded: false,
            dry_run: true,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let rendered = plan_unlock(&runner, &fs, &params)
            .expect("plan_unlock should succeed on 2-disk closed pool")
            .preview()
            .render();

        let pos = |needle: &str| {
            rendered
                .find(needle)
                .unwrap_or_else(|| panic!("expected {needle:?} in render, got: {rendered:?}"))
        };

        let p_note1 = pos("[ok]   disk disk1: found\n");
        let p_note2 = pos("[ok]   disk disk2: found\n");
        let p_open1 = pos("LUKS open /dev/disk/by-id/virtio-disk1");
        let p_open2 = pos("LUKS open /dev/disk/by-id/virtio-disk2");
        let p_scan = pos("btrfs device scan");
        let p_mount = pos("mount -> /mnt/storage");

        assert!(
            p_note1 < p_note2
                && p_note2 < p_open1
                && p_open1 < p_open2
                && p_open2 < p_scan
                && p_scan < p_mount,
            "preview chain notes < opens < scan < mount must hold; got: {rendered:?}",
        );

        assert!(
            rendered.contains(
                "cryptsetup open --type luks --key-file /run/keys/braid.key --keyfile-size 4096"
            ),
            "expected keyfile LUKS open argv, got: {rendered:?}",
        );
        assert!(
            !rendered.contains("--key-file=-"),
            "dry-run should not render passphrase-via-stdin argv, got: {rendered:?}",
        );
    }

    // Intent: when the pool is already mounted, `plan_unlock` returns an
    //   `UnlockPlan` with no open plan, the AlreadyMounted Info note, and zero
    //   steps; preview rendering emits exactly that note.
    // Why it exists: the note-only success path must not regress to the generic
    //   `nothing to do.` fallback or append spurious steps.
    // Scenario: 2-disk pool whose mountpoint check returns exit 0 and whose
    //   mountinfo device is a pool.json member's mapper.
    #[test]
    fn plan_unlock_note_only_success_when_already_mounted() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        membership::save_membership(&membership, &sp).expect("seed pool.json");
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ])
        .with_luks_dm("braid-disk1", "11111111-1111-1111-1111-111111111111");
        let runner = base_two_disk_runner().with_output(
            CmdRequest::MountpointCheck {
                path: MountPoint::new("/mnt/storage".to_owned()).into(),
            },
            unlock_ok_raw("mountpoint"),
        );

        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: None,
            allow_degraded: false,
            dry_run: true,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let plan = plan_unlock(&runner, &fs, &params)
            .expect("plan_unlock should succeed on already-mounted pool");

        assert!(
            plan.open_plan.is_none(),
            "open_plan must be None on already-mounted pool",
        );
        assert!(
            plan.steps.is_empty(),
            "steps must be empty on already-mounted pool, got: {:?}",
            plan.steps,
        );

        let rendered = plan.preview().render();
        assert_eq!(
            rendered, "pool already mounted at /mnt/storage\n",
            "note-only success must render exactly the Info note",
        );
    }

    // Intent: a non-btrfs filesystem at the mount point is refused with
    //   ProbeError::NotBtrfs, and unlock never says "pool already mounted".
    // Why it exists: unlock used to trust `mountpoint -q` exit 0, which
    //   util-linux returns for any filesystem. Unlock then reported the pool
    //   mounted and exited 0, and the dispatch finalizer chowned the foreign
    //   root and started braid-online.service over it.
    // Scenario: an ext4 disk or a tmpfs sits at /mnt/storage, and the
    //   operator (or braid-auto-unlock) runs `braid unlock`.
    #[test]
    fn plan_unlock_refuses_non_btrfs_filesystem_at_mount_point() {
        for (fstype, line) in [
            (
                "ext4",
                "36 35 0:32 / /mnt/storage rw shared:1 - ext4 /dev/sdb1 rw\n",
            ),
            (
                "tmpfs",
                "36 35 0:32 / /mnt/storage rw shared:1 - tmpfs tmpfs rw,size=1G\n",
            ),
        ] {
            let (_state_dir, sp) = isolated_paths();
            let config = test_config();
            let membership = two_disk_membership();
            let fs = unlock_storage_fs(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
            ])
            .with_mountinfo(line);
            let runner = base_two_disk_runner().with_output(
                CmdRequest::MountpointCheck {
                    path: MountPoint::new("/mnt/storage".to_owned()).into(),
                },
                unlock_ok_raw("mountpoint"),
            );
            let params = UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: None,
                key_file: None,
                allow_degraded: false,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            };

            let PlanFailure { notes, error } = plan_unlock(&runner, &fs, &params)
                .expect_err("unlock must refuse a non-btrfs filesystem at the mount point");

            assert!(
                matches!(
                    &error,
                    UnlockError::Mount(MountError::Probe(probe::ProbeError::NotBtrfs {
                        fstype: found,
                        ..
                    })) if found == fstype
                ),
                "{fstype}: expected NotBtrfs, got {error:?}",
            );
            assert!(
                !notes.iter().any(|note| matches!(
                    note,
                    PreviewNote::Info(text) if text.starts_with("pool already mounted")
                )),
                "{fstype}: a foreign mount must not be reported as the pool, got {notes:?}",
            );
        }
    }

    // Intent: a btrfs filesystem at the mount point that is provably not this
    //   pool is refused, and unlock never says "pool already mounted".
    // Why it exists: the fstype check alone accepts any btrfs, so a second
    //   btrfs volume at the mount point would still pass as the pool and the
    //   finalizer would take it over.
    // Scenario: an operator mounts a backup btrfs from /dev/sdb1 (no LUKS) at
    //   /mnt/storage, and braid-auto-unlock runs `braid unlock`.
    #[test]
    fn plan_unlock_refuses_btrfs_that_is_not_this_pool() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        membership::save_membership(&membership, &sp).expect("seed pool.json");
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/sys/class/block/sdb1",
        ])
        .with_mountinfo("36 35 0:32 / /mnt/storage rw shared:1 - btrfs /dev/sdb1 rw\n");
        let runner = base_two_disk_runner().with_output(
            CmdRequest::MountpointCheck {
                path: MountPoint::new("/mnt/storage".to_owned()).into(),
            },
            unlock_ok_raw("mountpoint"),
        );
        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: None,
            allow_degraded: false,
            dry_run: false,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let PlanFailure { notes, error } = plan_unlock(&runner, &fs, &params)
            .expect_err("unlock must refuse a btrfs that is not this pool");

        assert!(
            matches!(&error, UnlockError::Mount(MountError::OtherBtrfs(_))),
            "expected OtherBtrfs, got {error:?}",
        );
        assert_eq!(
            error.to_string(),
            "/mnt/storage holds a btrfs filesystem on /dev/sdb1 that is not this pool: \
             /dev/sdb1 is not a device-mapper device",
        );
        assert!(
            !notes.iter().any(|note| matches!(
                note,
                PreviewNote::Info(text) if text.starts_with("pool already mounted")
            )),
            "a foreign btrfs must not be reported as the pool, got {notes:?}",
        );
    }

    // Intent: plan_unlock refuses at the preflight gate when a pending-op
    //   journal exists, surfacing UnlockError::PendingOperation before any
    //   probe runs.
    // Why it exists: check_no_pending_operation is the sole producer of
    //   PendingOperation and had no unlock-level test; a regression that
    //   dropped it or reordered it past mount::plan_open_pool would unlock
    //   against possibly inconsistent membership and start emitting probe
    //   notes before the refusal.
    // Scenario: an add was interrupted, leaving pending-op.json on disk; the
    //   operator runs `braid unlock` and must be routed to `braid recover`
    //   instead.
    #[test]
    fn plan_unlock_refuses_when_pending_operation_present() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);
        let journal = crate::journal::build_journal(
            crate::membership::PoolMembership::empty(),
            crate::membership::PoolMembership::empty(),
            crate::journal::OpKind::Add {
                phase: crate::journal::AddPhase::PoolMutation,
                targets: crate::membership::LuksUuidMap::new(),
            },
        );
        crate::journal::write_journal(&sp, &journal).expect("seed pending-op.json");

        let runner = MockRunner::default();
        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: None,
            allow_degraded: false,
            dry_run: true,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let failure = match plan_unlock(&runner, &fs, &params) {
            Ok(_) => panic!("pending operation must refuse plan_unlock"),
            Err(failure) => failure,
        };
        assert!(
            failure.notes.is_empty(),
            "preflight refusal precedes probe, so notes must be empty, got: {:?}",
            failure.notes,
        );
        match &failure.error {
            UnlockError::PendingOperation(msg) => assert!(
                msg.contains("interrupted operation detected"),
                "expected canonical preflight message, got: {msg}",
            ),
            other => panic!("expected PendingOperation, got: {other:?}"),
        }
        assert!(
            runner.requests().is_empty(),
            "refusal must precede any subprocess, got: {:?}",
            runner.requests(),
        );
    }

    // Intent: a degraded refusal at the planner boundary preserves per-disk
    //   probe notes on `PlanFailure::notes` in probe order and routes the
    //   error as `UnlockError::Mount(MountError::DegradedRefused(_))`.
    // Why it exists: accumulated notes must survive the Err path so cmd_unlock
    //   can render context before the refusal message.
    // Scenario: 3-disk pool, disk3 classified as PresentNotLuks, no
    //   `--allow-degraded`.
    #[test]
    fn plan_unlock_preserves_notes_on_degraded_refused() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = unlock_luks_uuid_not_luks("/dev/disk/by-id/virtio-disk3");
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck { path: mp.into() },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2"]);

        let params = UnlockParams {
            config: &config,
            membership: &membership,
            paths: &sp,
            passphrase_stdin: false,
            passphrase_file: None,
            key_file: None,
            allow_degraded: false,
            dry_run: true,
            sleeper: &crate::progress::NoopSleeper,
            backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
        };

        let failure = match plan_unlock(&runner, &fs, &params) {
            Ok(_) => panic!("degraded refusal must surface as Err"),
            Err(failure) => failure,
        };

        let per_disk: Vec<&PreviewNote> = failure
            .notes
            .iter()
            .filter(|n| matches!(n, PreviewNote::PerDisk { .. }))
            .collect();
        assert_eq!(
            per_disk.len(),
            3,
            "PlanFailure::notes must carry one per-disk note per membership disk, got: {:?}",
            failure.notes,
        );
        assert!(
            matches!(
                per_disk[0],
                PreviewNote::PerDisk { name, level: NoteLevel::Ok, .. } if name == "disk1",
            ),
            "first note must be disk1 Ok, got: {:?}",
            per_disk[0],
        );
        assert!(
            matches!(
                per_disk[1],
                PreviewNote::PerDisk { name, level: NoteLevel::Ok, .. } if name == "disk2",
            ),
            "second note must be disk2 Ok, got: {:?}",
            per_disk[1],
        );
        assert!(
            matches!(
                per_disk[2],
                PreviewNote::PerDisk { name, level: NoteLevel::Skip, .. } if name == "disk3",
            ),
            "third note must be disk3 Skip, got: {:?}",
            per_disk[2],
        );

        let err = failure.error;
        assert!(
            matches!(&err, UnlockError::Mount(MountError::DegradedRefused(_))),
            "expected DegradedRefused, got: {err:?}",
        );
    }

    // Intent: `cmd_unlock` warns when its best-effort post-mount
    //   `probe_pool` returns an error, while still succeeding.
    // Why it exists: post-mount enrichment failures used to disappear
    //   silently, leaving operators no hint that pool.json metadata refresh
    //   was skipped.
    // Scenario: 2-disk pool, clean unlock and mount. Mountinfo declares
    //   `/mnt/storage` as btrfs, but `btrfs filesystem show` fails during the
    //   best-effort metadata probe.
    #[test]
    fn unlock_warns_when_post_mount_probe_errors() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);
        let runner = base_two_disk_runner();
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner = unlock_with_mount_ok(
            runner.with_output(scan_req, scan_out),
            "/dev/mapper/braid-disk1",
            &mp,
        )
        .with_output(
            CmdRequest::BtrfsFilesystemShow {
                mount_point: mp.clone(),
            },
            unlock_err_raw("btrfs filesystem show", 1, "no devices found"),
        )
        .with_output(balance_req, balance_out);
        let tmp = unlock_passphrase_file();

        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(cmd_unlock(
                &runner,
                &fs,
                &UnlockParams {
                    config: &config,
                    membership: &membership,
                    paths: &sp,
                    passphrase_stdin: false,
                    passphrase_file: Some(tmp.path()),
                    key_file: None,
                    allow_degraded: false,
                    dry_run: false,
                    sleeper: &crate::progress::NoopSleeper,
                    backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(
                    ),
                },
            ));
        });

        result
            .expect("cmd_unlock should run")
            .expect("unlock should tolerate post-mount probe errors");
        assert_eq!(
            captured
                .matches("Warning: failed to probe pool for metadata refresh: ")
                .count(),
            1,
            "expected one metadata-refresh warning, got: {captured:?}"
        );
        assert!(
            captured.contains("no devices found"),
            "warning should include the probe error detail, got: {captured:?}"
        );
    }

    // Intent: `cmd_unlock` must tolerate a post-mount `probe_pool` that returns
    //   `Ok(PoolState { mounted: false, devices: vec![], ... })` without
    //   enriching pool.json, without failing, and without emitting the
    //   probe-error warning.
    // Why it exists: post-mount enrichment is best-effort; a readable
    //   mountinfo without the target must not become a hard failure or stale
    //   metadata write, and must stay distinct from real probe errors.
    // Scenario: 3-disk pool, clean mount. The best-effort post-mount probe sees
    //   well-formed mountinfo with no `/mnt/storage` entry.
    #[test]
    fn unlock_tolerates_post_mount_probe_mounted_false() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        membership::save_membership(&membership, &sp)
            .expect("seed pool.json for assertion baseline");

        // Use the rootfs-only mountinfo body so the post-mount probe sees no
        // `/mnt/storage` entry and must leave pool.json unenriched.
        let fs = mount_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk3",
            "33333333-3333-3333-3333-333333333333",
        );
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
                "/dev/disk/by-id/virtio-disk3",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2", "braid-disk3"]);
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk3");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk3", "braid-disk3");
        let runner = runner.with_output(scan_req, scan_out);
        let runner = unlock_with_mount_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);
        let tmp = unlock_passphrase_file();

        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(cmd_unlock(
                &runner,
                &fs,
                &UnlockParams {
                    config: &config,
                    membership: &membership,
                    paths: &sp,
                    passphrase_stdin: false,
                    passphrase_file: Some(tmp.path()),
                    key_file: None,
                    allow_degraded: false,
                    dry_run: false,
                    sleeper: &crate::progress::NoopSleeper,
                    backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(
                    ),
                },
            ));
        });

        result
            .expect("cmd_unlock should run")
            .expect("unlock should tolerate probe_pool returning mounted=false");
        assert!(
            !captured.contains("Warning: failed to probe pool for metadata refresh: "),
            "mounted=false race should not emit probe-error warning, got: {captured:?}"
        );

        let loaded = membership::load_membership(&sp)
            .expect("pool.json should still be loadable after unlock");
        for name in ["disk1", "disk2", "disk3"] {
            let disk_name = crate::types::DiskName::parse(name).unwrap();
            let member = loaded
                .by_name(&disk_name)
                .map(|(_, member)| member)
                .unwrap_or_else(|| panic!("missing disk {name} in pool.json"));
            assert!(
                member.devid.is_none(),
                "{name}.devid must remain None when probe_pool returns \
                 mounted=false, got: {:?}",
                member.devid
            );
        }
    }

    // Intent: `cmd_unlock` must tolerate a post-mount `probe_pool` that
    //   returns `Err(ProbeError::Parse(_))` without enriching membership
    //   metadata and without failing.
    // Why it exists: post-mount enrichment is best-effort. The sibling test
    //   pins the `Ok(mounted=false)` race; this pins the realistic Err branch
    //   -- a parser drift after a nixpkgs bump.
    // Scenario: 3-disk pool, clean mount. Mountinfo declares `/mnt/storage` as
    //   btrfs, but `btrfs filesystem show` returns malformed stdout lacking
    //   `Total devices`, so the post-mount probe yields
    //   `Err(ProbeError::Parse(_))`.
    #[test]
    fn unlock_tolerates_post_mount_probe_err() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        membership::save_membership(&membership, &sp)
            .expect("seed pool.json for assertion baseline");

        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ]);

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk3",
            "33333333-3333-3333-3333-333333333333",
        );
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
                "/dev/disk/by-id/virtio-disk3",
            ])
            .with_mappers_closed(&["braid-disk1", "braid-disk2", "braid-disk3"]);
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk3");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk3", "braid-disk3");
        let runner = runner.with_output(scan_req, scan_out);
        let runner = unlock_with_mount_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);
        let runner = runner.with_output(
            CmdRequest::BtrfsFilesystemShow {
                mount_point: mp.clone(),
            },
            RawCommandOutput {
                cmd: "btrfs filesystem show".to_owned(),
                stdout: "This is not btrfs output at all\nrandom garbage data".to_owned(),
                stderr: String::new(),
                exit_status: 0,
            },
        );
        let tmp = unlock_passphrase_file();

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(tmp.path()),
                key_file: None,
                allow_degraded: false,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        result.expect("unlock should tolerate probe_pool returning Err(ProbeError::Parse(_))");

        let loaded = membership::load_membership(&sp)
            .expect("pool.json should still be loadable after unlock");
        for name in ["disk1", "disk2", "disk3"] {
            let disk_name = crate::types::DiskName::parse(name).unwrap();
            let member = loaded
                .by_name(&disk_name)
                .map(|(_, member)| member)
                .unwrap_or_else(|| panic!("missing disk {name} in pool.json"));
            assert!(
                member.devid.is_none(),
                "{name}.devid must remain None when probe_pool returns Err, got: {:?}",
                member.devid
            );
            assert!(
                member.added_at.is_none(),
                "{name}.added_at must remain None when probe_pool returns Err, got: {:?}",
                member.added_at
            );
        }
    }

    // Intent: `cmd_unlock` must tolerate a `save_membership` failure on the
    //   post-mount enrichment path without failing the command.
    // Why it exists: the mount has already succeeded by the time enrichment
    //   runs; using `?` on the best-effort pool.json write would report a
    //   failed unlock even though the pool is online.
    // Scenario: 3-disk pool, clean mount, and a successful post-mount probe,
    //   but pool.json is a directory so the atomic save cannot replace it.
    #[test]
    fn unlock_tolerates_post_mount_save_membership_failure() {
        let (_state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();
        std::fs::create_dir(sp.pool_json()).expect("pool.json blocker directory");

        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
        ])
        // The post-mount probe reads each opened mapper's dm UUID; planning
        // sees the mappers closed and never reads it.
        .with_dm(crate::test_fixtures::canonical_dm_table());

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk3",
            "33333333-3333-3333-3333-333333333333",
        );
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);

        let closed_status = |mapper: &str| RawCommandOutput {
            cmd: format!("cryptsetup status {mapper}"),
            stdout: String::new(),
            stderr: format!("/dev/mapper/{mapper} is inactive.\n"),
            exit_status: 4,
        };
        let active_status = |mapper: &str, underlying: &str| RawCommandOutput {
            cmd: format!("cryptsetup status {mapper}"),
            stdout: format!(
                "/dev/mapper/{mapper} is active and is in use.\n\
                 \ttype:    LUKS2\n\
                 \tcipher:  aes-xts-plain64\n\
                 \tdevice:  {underlying}\n\
                 \tsector size:  512\n"
            ),
            stderr: String::new(),
            exit_status: 0,
        };

        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
                "/dev/disk/by-id/virtio-disk3",
            ])
            // Status is checked during planning, checked again immediately
            // before open, then checked by the post-mount metadata probe.
            .with_output_sequence(
                CmdRequest::CryptsetupStatus {
                    mapper: MapperName::from_basename("braid-disk1".into()),
                },
                vec![
                    closed_status("braid-disk1"),
                    closed_status("braid-disk1"),
                    active_status("braid-disk1", "/dev/disk/by-id/virtio-disk1"),
                ],
            )
            .with_output_sequence(
                CmdRequest::CryptsetupStatus {
                    mapper: MapperName::from_basename("braid-disk2".into()),
                },
                vec![
                    closed_status("braid-disk2"),
                    closed_status("braid-disk2"),
                    active_status("braid-disk2", "/dev/disk/by-id/virtio-disk2"),
                ],
            )
            .with_output_sequence(
                CmdRequest::CryptsetupStatus {
                    mapper: MapperName::from_basename("braid-disk3".into()),
                },
                vec![
                    closed_status("braid-disk3"),
                    closed_status("braid-disk3"),
                    active_status("braid-disk3", "/dev/disk/by-id/virtio-disk3"),
                ],
            );
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk1");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk2");
        let runner = unlock_with_test_passphrase_ok(runner, "/dev/disk/by-id/virtio-disk3");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk1", "braid-disk1");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk2", "braid-disk2");
        let runner =
            unlock_with_open_mapper_ok(runner, "/dev/disk/by-id/virtio-disk3", "braid-disk3");
        let runner = runner.with_output(scan_req, scan_out).with_output(
            CmdRequest::BtrfsFilesystemShow {
                mount_point: mp.clone(),
            },
            RawCommandOutput {
                cmd: "btrfs filesystem show".to_owned(),
                stdout: "\
Label: none  uuid: aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n\
\tTotal devices 3 FS bytes used 16.17MiB\n\
\tdevid    1 size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk1\n\
\tdevid    2 size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk2\n\
\tdevid    3 size 496.00MiB used 121.56MiB path /dev/mapper/braid-disk3\n"
                    .to_owned(),
                stderr: String::new(),
                exit_status: 0,
            },
        );
        let runner = unlock_with_mount_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);
        let tmp = unlock_passphrase_file();

        let mut result = None;
        let captured = crate::status_tag::testing::capture_with_color(false, || {
            result = Some(cmd_unlock(
                &runner,
                &fs,
                &UnlockParams {
                    config: &config,
                    membership: &membership,
                    paths: &sp,
                    passphrase_stdin: false,
                    passphrase_file: Some(tmp.path()),
                    key_file: None,
                    allow_degraded: false,
                    dry_run: false,
                    sleeper: &crate::progress::NoopSleeper,
                    backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(
                    ),
                },
            ));
        });

        result
            .expect("cmd_unlock should run")
            .expect("unlock should tolerate post-mount save_membership failure");
        assert!(
            runner.requests().iter().any(|r| matches!(
                r,
                CmdRequest::Mount {
                    device,
                    mount_point
                } if device == "/dev/mapper/braid-disk1" && mount_point == &mp
            )),
            "unlock should have mounted the pool before the save failure"
        );
        assert_eq!(
            captured
                .matches("Warning: failed to save enriched membership: ")
                .count(),
            1,
            "expected one save-membership warning, got: {captured:?}"
        );
    }

    // Intent: when every membership disk's mapper is already open, `cmd_unlock`
    //   must take the mount-only branch and never call `resolve_credential`.
    // Why it exists: a refactor that hoists credential resolution above the
    //   empty-unlock branch would break redundant unlock UX and error on
    //   operators who supplied no real credentials for an already-open pool.
    // Scenario: 3-disk pool, all mappers already open, with `passphrase_file`
    //   pointing at a path that does not exist.
    #[test]
    fn cmd_unlock_skips_credential_resolution_when_nothing_to_unlock() {
        let (state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = unlock_three_disk_membership();

        // Use the rootfs-only mountinfo body; the pool starts unmounted while
        // all three by-id devices and all three mapper paths exist.
        let fs = mount_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
            "/dev/disk/by-id/virtio-disk3",
            "/dev/mapper/braid-disk1",
            "/dev/mapper/braid-disk2",
            "/dev/mapper/braid-disk3",
        ])
        .with_dm(crate::test_fixtures::canonical_dm_table());

        let mp = MountPoint::new("/mnt/storage".to_owned());
        let (uuid1_req, uuid1_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk1",
            "11111111-1111-1111-1111-111111111111",
        );
        let (uuid2_req, uuid2_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk2",
            "22222222-2222-2222-2222-222222222222",
        );
        let (uuid3_req, uuid3_out) = luks_uuid_ok(
            "/dev/disk/by-id/virtio-disk3",
            "33333333-3333-3333-3333-333333333333",
        );
        let (scan_req, scan_out) = unlock_btrfs_device_scan_ok();
        let (balance_req, balance_out) = unlock_btrfs_balance_status_idle(&mp);
        let runner = MockRunner::default()
            .with_output(
                CmdRequest::MountpointCheck {
                    path: mp.clone().into(),
                },
                unlock_err_raw("mountpoint", 1, ""),
            )
            .with_output(uuid1_req, uuid1_out)
            .with_output(uuid2_req, uuid2_out)
            .with_output(uuid3_req, uuid3_out)
            .with_luks_dump_text_luks2_for(&[
                "/dev/disk/by-id/virtio-disk1",
                "/dev/disk/by-id/virtio-disk2",
                "/dev/disk/by-id/virtio-disk3",
            ]);
        let runner = unlock_with_three_mappers_open(runner)
            // No CryptsetupTestPassphrase / CryptsetupLuksOpen mocks -- if
            // the code takes the unlock-and-mount branch, these lookups miss.
            .with_output(scan_req, scan_out);
        let runner = unlock_with_mount_ok(runner, "/dev/mapper/braid-disk1", &mp)
            .with_output(balance_req, balance_out);

        // Nonexistent path anchored under the freshly-created, empty isolated_paths()
        // tempdir: a child we never write is guaranteed absent independent of global
        // filesystem state. resolve_credential reads the passphrase file eagerly
        // (luks::read_passphrase), so if dispatch regresses and hoists
        // resolve_credential above the empty-to_unlock check, the read of this
        // absent path fails before Ok(()).
        let bogus = state_dir.path().join("missing-passphrase");

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(&bogus),
                key_file: None,
                allow_degraded: false,
                dry_run: false,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        result.expect(
            "unlock with all mappers already open must take the mount-only \
             branch and never attempt to read the (nonexistent) passphrase file",
        );
    }

    // Intent: `cmd_unlock --dry-run` must render the preview and return WITHOUT
    //   resolving the unlock credential, even when there ARE disks to unlock.
    // Why it exists: the dry-run gate in cmd_unlock returns before plan.execute,
    //   the only path that calls resolve_credential. A refactor hoisting
    //   resolve_credential above the `if params.dry_run` gate would make dry-run
    //   read the passphrase -- violating ADR 022's side-effect-free preview
    //   contract. The sibling cmd_unlock_skips_credential_resolution_when_nothing_
    //   to_unlock pins the empty-to_unlock skip, not the dry-run skip; the two
    //   plan_unlock_dry_run_render_* tests call plan_unlock directly (which never
    //   resolves a credential), so neither catches this regression.
    // Scenario: operator runs `braid unlock --dry-run --passphrase-file <path>`
    //   against a 2-disk closed pool (both mappers closed -> to_unlock non-empty)
    //   where the passphrase file does not exist.
    #[test]
    fn cmd_unlock_dry_run_skips_credential_resolution_with_disks_to_unlock() {
        let (state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);
        let runner = base_two_disk_runner();

        // Nonexistent path anchored under the freshly-created, empty isolated_paths()
        // tempdir: a child we never write is guaranteed absent independent of global
        // filesystem state. resolve_credential reads the passphrase file eagerly
        // (luks::read_passphrase), so if dry-run regresses and resolves the credential,
        // the read of this absent path fails before Ok(()).
        let bogus = state_dir.path().join("missing-passphrase");

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: Some(&bogus),
                key_file: None,
                allow_degraded: false,
                dry_run: true,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        result.expect(
            "dry-run with disks to unlock must render the preview and return \
             without reading the (nonexistent) passphrase file",
        );

        // Future-proof + self-documenting: even if base_two_disk_runner ever
        // gains open/mount mocks (removing the implicit missing-mock backstop),
        // dry-run must still issue ZERO execute-only commands. This denylist is
        // the complete set the unlock execute path can run (credential verify +
        // LUKS open + scan + mount, both passphrase and keyfile); none are issued
        // by plan_unlock's probe, so any hit means execute wrongly ran.
        let executed: Vec<CmdRequest> = runner
            .requests()
            .into_iter()
            .filter(|r| {
                matches!(
                    r,
                    CmdRequest::CryptsetupTestPassphrase { .. }
                        | CmdRequest::CryptsetupTestKeyFile { .. }
                        | CmdRequest::CryptsetupLuksOpen { .. }
                        | CmdRequest::CryptsetupLuksOpenKeyFile { .. }
                        | CmdRequest::BtrfsDeviceScanAll
                        | CmdRequest::Mount { .. }
                        | CmdRequest::MountWithOptions { .. }
                )
            })
            .collect();
        assert!(
            executed.is_empty(),
            "dry-run must issue zero execute-only commands, got: {executed:?}",
        );
    }

    // Intent: `cmd_unlock --dry-run --key-file <path>` must render the preview and
    //   return WITHOUT validating (stat-ing) the operator-supplied keyfile, even
    //   when there ARE disks to unlock.
    // Why it exists: keyfile validation (luks::validate_user_keyfile_path) runs only
    //   inside resolve_credential, which cmd_unlock reaches only via plan.execute --
    //   strictly after the `if params.dry_run` return. A refactor hoisting
    //   resolve_credential above that gate would make dry-run stat the keyfile,
    //   violating ADR 022's side-effect-free preview contract. validate_user_keyfile_path
    //   stats via std::fs::symlink_metadata, NOT through the runner, so the stat never
    //   appears in runner.requests(): Ok(()) is the load-bearing proof the stat was
    //   skipped -- a regressed gate stats the absent path and returns
    //   LuksError::Validation("keyfile not found: ...") before Ok(()). The
    //   zero-execute-commands denylist is the defense-in-depth backstop against the
    //   broader execute path running, not the witness for keyfile validation.
    //   Complementary coverage: keyfile-branch preview render content is pinned at the
    //   plan_unlock level by plan_unlock_dry_run_render_2_closed_disks_with_key_file;
    //   this test pins cmd_unlock's gate ordering for the keyfile branch. The
    //   passphrase analog cmd_unlock_dry_run_skips_credential_resolution_with_disks_to_
    //   unlock guards the same gate with key_file: None, so it never exercises this
    //   stat seam.
    // Scenario: auto-unlock operator runs `braid unlock --dry-run --key-file
    //   /run/keys/braid.key` against a 2-disk closed pool (both mappers closed ->
    //   to_unlock non-empty) where the key file does not exist.
    #[test]
    fn cmd_unlock_dry_run_skips_keyfile_validation_with_disks_to_unlock() {
        let (state_dir, sp) = isolated_paths();
        let config = test_config();
        let membership = two_disk_membership();
        let fs = unlock_storage_fs(&[
            "/dev/disk/by-id/virtio-disk1",
            "/dev/disk/by-id/virtio-disk2",
        ]);
        let runner = base_two_disk_runner();

        // Nonexistent path anchored under the freshly-created, empty isolated_paths()
        // tempdir: a child we never write is guaranteed absent independent of global
        // filesystem state. validate_user_keyfile_path stats this via std::fs outside
        // the runner, so a genuinely-absent path (not a wrong-size temp file) is the
        // clean witness -- if dry-run regresses and resolves the credential,
        // symlink_metadata fails and returns Err before Ok(()).
        let bogus = state_dir.path().join("missing-braid.key");

        let result = cmd_unlock(
            &runner,
            &fs,
            &UnlockParams {
                config: &config,
                membership: &membership,
                paths: &sp,
                passphrase_stdin: false,
                passphrase_file: None,
                key_file: Some(&bogus),
                allow_degraded: false,
                dry_run: true,
                sleeper: &crate::progress::NoopSleeper,
                backing_path_resolver: crate::test_fixtures::mock_virtio_backing_path_resolver(),
            },
        );

        result.expect(
            "dry-run with disks to unlock must render the preview and return \
             without validating the (nonexistent) key file",
        );

        // Future-proof + self-documenting: even if base_two_disk_runner ever
        // gains open/mount mocks (removing the implicit missing-mock backstop),
        // dry-run must still issue ZERO execute-only commands. This denylist is
        // the complete set the unlock execute path can run (credential verify +
        // LUKS open + scan + mount, both passphrase and keyfile); none are issued
        // by plan_unlock's probe, so any hit means execute wrongly ran.
        let executed: Vec<CmdRequest> = runner
            .requests()
            .into_iter()
            .filter(|r| {
                matches!(
                    r,
                    CmdRequest::CryptsetupTestPassphrase { .. }
                        | CmdRequest::CryptsetupTestKeyFile { .. }
                        | CmdRequest::CryptsetupLuksOpen { .. }
                        | CmdRequest::CryptsetupLuksOpenKeyFile { .. }
                        | CmdRequest::BtrfsDeviceScanAll
                        | CmdRequest::Mount { .. }
                        | CmdRequest::MountWithOptions { .. }
                )
            })
            .collect();
        assert!(
            executed.is_empty(),
            "dry-run must issue zero execute-only commands, got: {executed:?}",
        );
    }
}
