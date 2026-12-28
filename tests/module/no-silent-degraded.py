import json

start_all()
machine.wait_for_unit("multi-user.target")

# Seed pool.json with all 3 members including the bricked disk3.
# braid discover can't be used here -- it only finds disks with intact LUKS
# headers, so it would miss disk3, and unlock wouldn't know a member is missing.
UUIDS = {
    "disk1": "11111111-1111-1111-1111-111111111111",
    "disk2": "22222222-2222-2222-2222-222222222222",
    "disk3": "33333333-3333-3333-3333-333333333333",
}
pool = json.dumps({"disks": {
    UUIDS[d]: {"name": d, "by_id": f"/dev/disk/by-id/virtio-{d}"}
    for d in ["disk1", "disk2", "disk3"]
}})
machine.succeed(f"mkdir -p /var/lib/braid && echo '{pool}' > /var/lib/braid/pool.json")

with subtest("Pool is not mounted after boot (LUKS closed, no mount unit)"):
    machine.fail("mountpoint -q /mnt/storage")

with subtest("Open LUKS on surviving disks and scan for btrfs members"):
    # Simulate the state where LUKS devices are open but braid-unlock hasn't
    # run yet (e.g. auto-unlock opened them, or user opened manually).
    machine.succeed(
        "echo -n 'testpassphrase' | cryptsetup luksOpen --key-file=- "
        "/dev/disk/by-id/virtio-disk1 braid-disk1"
    )
    machine.succeed(
        "echo -n 'testpassphrase' | cryptsetup luksOpen --key-file=- "
        "/dev/disk/by-id/virtio-disk2 braid-disk2"
    )
    # disk3 is bricked — cannot open

    # Let the kernel discover the (incomplete) btrfs pool
    machine.succeed("btrfs device scan")

# Intent: Check the suggested journal query against a real mount refusal.
# Why it exists: mount's stderr can omit the missing Btrfs device.
# Scenario: A stale membership file lists only the surviving disks, so
# the kernel detects the missing member before braid can warn about it.
with subtest("Kernel refusal points to the missing member in the journal"):
    stale = json.loads(pool)
    del stale["disks"][UUIDS["disk3"]]
    machine.succeed(f"echo '{json.dumps(stale)}' > /var/lib/braid/pool.json")
    code, output = machine.execute(
        "echo -n 'testpassphrase' | braid unlock --passphrase-stdin 2>&1"
    )
    assert code != 0 and "mount failed (exit" in output, output
    query = "sudo journalctl -k -b --since '5 minutes ago' --grep BTRFS"
    assert query in output, output
    machine.succeed("journalctl --sync")
    messages = machine.succeed(query)
    assert "is missing" in messages, messages
    machine.fail("mountpoint -q /mnt/storage")
    machine.succeed(f"echo '{pool}' > /var/lib/braid/pool.json")

with subtest("Direct mount without -o degraded refuses to mount with missing device"):
    # This is the critical assertion: without 'degraded', btrfs refuses to
    # mount a RAID1 pool that has a missing member device. This proves that
    # removing 'degraded' from fstab/fileSystems prevents silent degraded mounts.
    machine.fail("mount /dev/mapper/braid-disk1 /mnt/storage")
    machine.fail("mountpoint -q /mnt/storage")

with subtest("braid unlock refuses degraded mount without --allow-degraded"):
    ret = machine.execute(
        "echo -n 'testpassphrase' | braid unlock --passphrase-stdin 2>&1"
    )
    assert ret[0] != 0, "Expected refusal"
    assert "refusing to mount degraded" in ret[1], \
        f"Expected 'refusing to mount degraded' in output, got: {ret[1]}"
    assert "journalctl" not in ret[1], ret[1]
    machine.fail("mountpoint -q /mnt/storage")

with subtest("braid unlock --allow-degraded mounts degraded"):
    machine.succeed(
        "echo -n 'testpassphrase' | braid unlock --passphrase-stdin --allow-degraded"
    )
    machine.succeed("mountpoint -q /mnt/storage")

with subtest("Pool shows degraded state with missing device"):
    fi_show = machine.succeed("btrfs fi show /mnt/storage")
    print(f"Pool:\n{fi_show}")

    assert "/dev/mapper/braid-disk1" in fi_show, f"disk1 missing:\n{fi_show}"
    assert "/dev/mapper/braid-disk2" in fi_show, f"disk2 missing:\n{fi_show}"
    assert "missing" in fi_show.lower(), f"Expected 'missing' device:\n{fi_show}"

with subtest("Data written before drive death survived"):
    content = machine.succeed("cat /mnt/storage/survived.txt").strip()
    assert content == "data written before drive death", (
        f"Expected 'data written before drive death', got '{content}'"
    )

machine.shutdown()
