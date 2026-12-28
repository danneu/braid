# Intent: Check that an explicit scrub limit bounds both RAID1 devices
# and distinguish real restoration from a resume that exits early.
#
# Why it exists: The scrub conflict tests need a predictable window in which
# the kernel still has a scrub in flight. Older btrfs-progs restored limits
# before waiting for each device, so one disk could run unthrottled.
#
# Scenario: A pin upgrade changes how btrfs-progs applies the temporary rate.
# Use a different preset so early restoration is visible during a bounded
# run. The scheduler also tries resume before starting a fresh scrub.
# A no-work resume can replace both presets before the start saves them.

import time

start_all()
machine.wait_for_unit("multi-user.target")

MOUNT = "/mnt/storage"
RATE_ARG = "20m"
RATE_BYTES = 20 * 1024 * 1024
PAYLOAD_MIB = 400
# RAID1: each device holds a full copy of the payload and scrubs it at
# RATE_BYTES/s in parallel, so the nominal wall time is 400/20 = 20s. Assert
# half of that -- generous against rate overshoot, and far above the ~1s an
# unthrottled scrub of this payload takes on the builder.
FLOOR_SECONDS = (PAYLOAD_MIB * 1024 * 1024) / RATE_BYTES / 2


def knobs():
    """Both devices' scrub_speed_max values, in devid order."""
    return machine.succeed(f"cat {KNOB1} {KNOB2}").split()


def wait_scrub_finished(t0):
    """Poll until the scrub reports finished; return the wall time since t0."""
    status = ""
    for _ in range(120):
        status = machine.succeed(f"btrfs scrub status {MOUNT}")
        if "finished" in status:
            return time.monotonic() - t0
        time.sleep(1)
    raise AssertionError("scrub did not finish within 120s:\n" + status)


# --- Setup ---

with subtest("Setup: 2-drive btrfs RAID1, payload, sysfs knobs exist"):
    d1 = "/dev/disk/by-id/virtio-disk1"
    d2 = "/dev/disk/by-id/virtio-disk2"
    machine.succeed(f"mkfs.btrfs -f -d raid1 -m raid1 {d1} {d2}")
    machine.succeed(f"mkdir -p {MOUNT}")
    machine.succeed(f"mount {d1} {MOUNT}")
    machine.succeed(
        f"dd if=/dev/urandom of={MOUNT}/payload bs=1M count={PAYLOAD_MIB} status=none"
    )
    machine.succeed("sync")
    fsid = machine.succeed(
        f"btrfs filesystem show {MOUNT} | sed -n 's/.*uuid: //p'"
    ).strip()
    KNOB1 = f"/sys/fs/btrfs/{fsid}/devinfo/1/scrub_speed_max"
    KNOB2 = f"/sys/fs/btrfs/{fsid}/devinfo/2/scrub_speed_max"
    machine.succeed(f"btrfs scrub limit -a -l 40m {MOUNT}")
    preset = knobs()
    assert preset == [str(40 * 1024 * 1024)] * 2, preset

with subtest("explicit limit overrides the preset on both devices"):
    t0 = time.monotonic()
    # Redirect the forked child's output so the driver returns during the run.
    machine.succeed(f"btrfs scrub start --limit {RATE_ARG} {MOUNT} >/dev/null 2>&1")
    machine.wait_until_succeeds(f"btrfs scrub status {MOUNT} | grep -w running")
    active = knobs()
    assert active == [str(RATE_BYTES)] * 2, f"limits during scrub: {active}"

    wall = wait_scrub_finished(t0)
    assert wall >= FLOOR_SECONDS, (
        f"{PAYLOAD_MIB} MiB per device at {RATE_ARG}/s finished in {wall:.2f}s, "
        f"below the {FLOOR_SECONDS:.0f}s floor"
    )

with subtest("completion restores both devices' previous limits"):
    after = knobs()
    assert after == preset, f"expected {preset}, got {after}"

with subtest("cancel and real resume each restore distinct per-device limits"):
    machine.succeed(f"btrfs scrub limit -d 2 -l 60m {MOUNT}")
    distinct = [str(m * 1024 * 1024) for m in (40, 60)]
    assert knobs() == distinct
    machine.succeed(f"btrfs scrub start --limit 1m {MOUNT} >/dev/null 2>&1")
    machine.wait_until_succeeds(f"btrfs scrub status {MOUNT} | grep -w running")
    machine.succeed(f"btrfs scrub cancel {MOUNT}")
    # Cancel returns before the background process finishes its cleanup.
    machine.wait_until_succeeds(
        f"test $(cat {KNOB1}) = {distinct[0]} && test $(cat {KNOB2}) = {distinct[1]}"
    )
    machine.succeed(f"btrfs scrub resume --limit {RATE_ARG} {MOUNT} >/dev/null 2>&1")
    machine.wait_until_succeeds(f"btrfs scrub status {MOUNT} | grep -w running")
    active = knobs()
    assert active == [str(RATE_BYTES)] * 2, active
    wait_scrub_finished(time.monotonic())
    after = knobs()
    assert after == distinct, after

with subtest("resume with no unfinished work changes both limits before fallback"):
    for option, expected in [("", "0"), (f"--limit {RATE_ARG}", str(RATE_BYTES))]:
        machine.succeed(f"btrfs scrub limit -d 1 -l 40m {MOUNT}")
        machine.succeed(f"btrfs scrub limit -d 2 -l 60m {MOUNT}")
        before = knobs()
        assert before == distinct, before
        code, output = machine.execute(f"btrfs scrub resume -B {option} {MOUNT} 2>&1")
        assert code == 2 and "nothing to resume" in output, (code, output)
        leaked = knobs()
        assert leaked == [expected] * 2, (before, leaked)
        machine.succeed(f"btrfs scrub start -B {option} {MOUNT}")
        after = knobs()
        assert after == leaked, (leaked, after)

machine.shutdown()
