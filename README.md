# mixraid

A checksummed, double-parity array for drives of mixed sizes, served as a
Linux block device through ublk. You put any filesystem on top.

**Experimental. Do not put data on it that you are not willing to lose.**
It has run on files and loop devices only, never yet on real disks.

## What it does

- **Mixed sizes.** Drives are cut into 1 GiB slabs. A chunk takes one
  slab from each of several drives (data + P + Q), from the drives with
  the most free space first, so drives of any sizes fill up together.
  Usable space is roughly the total minus the two largest drives.
- **Any two drives may fail.** Double parity by default (`--parity 1`
  for single).
- **Checksums.** Every 4 KiB block, parity included, has a CRC32C kept
  in three places. Reads verify and repair from parity; `scrub` checks
  everything.
- **Discard.** `fstrim` or the `discard` mount option tells mixraid
  which stripes hold nothing, so scrub and rebuild skip them.
- **No write hole.** A write-ahead log, in three copies on the drives
  themselves, makes every stripe update all-or-nothing across a power
  cut. No separate log device is needed.

## Build

    cargo build --release        # target/release/mixraid

Serving a device needs Linux with the `ublk_drv` module (`modprobe
ublk_drv`, kernel 6.0 or later) and root. Everything else, including
`plan`, `create`, `scrub` and the tests, builds and runs anywhere.

## Walkthrough

### 1. See what a set of drives would hold

`plan` writes nothing. Sizes are `12T` (binary, as `lsblk` prints),
`14TB` (decimal, as on the label) or bytes.

    $ mixraid plan 12T 12T 12T 8T 8T 4T
    6 drives, 56.00 TiB raw, parity 2

     width   chunks          raw         data
         6     4095    23.99 TiB    15.95 TiB
         5     4096    20.00 TiB    11.96 TiB
         3     4092    11.99 TiB     3.98 TiB

    usable      31.90 TiB  (57.0% of raw)
    log          4.00 GiB  x3 copies

Chunks are six wide while all six drives have room, then five wide, and
so on. If the smallest sizes leave space that no chunk can use, `plan`
says how much and on which drives.

### 2. Make a pool

    $ truncate -s 12G d0.img d1.img d2.img
    $ truncate -s 8G d3.img d4.img
    $ truncate -s 4G d5.img
    $ mixraid create --log 1G d?.img
    pool 14dc2655a6df04ff, map generation 1, parity 2
      drive 0    12.00 GiB  Ok
      ...
      drive 5     4.00 GiB  Ok
    size 26.92 GiB

A drive is a block device (`/dev/sdX`, a partition) or a regular file;
the examples use files. On Linux both are opened with O_DIRECT, and a
block device is opened exclusively, so it cannot be mounted or served
twice. `create` destroys what the drives held. Options: `--parity 1|2`,
`--max-width N` (most drives in one chunk, default 16), `--log SIZE`
(default 4G; it is kept three times).

**Fast and slow drives.** A drive is fast if it has no seek times
(flash) and slow otherwise. A block device is what the kernel says it
is; a regular file counts as slow. `--fast` and `--slow` say it for the
files that follow them:

    $ mixraid create --slow /dev/sd[a-f] --fast /dev/nvme0n1p4 /dev/nvme1n1p4 /dev/nvme2n1p4

If at least three drives are fast, the log is kept on fast drives only,
and a flush stops there: the blocks it covers are written to their
places on the slow drives later, many at a time and in the order of the
drive. A small synced write then costs the slow drives one read of its
stripe and nothing else. With fewer the log is where it would be without them: one
copy on a slow drive would set the pace for all three. What is left of
a fast drive holds data like any other drive. `status` shows which
drives are fast and where the log is. `add --fast` brings a fast drive
into an existing pool, and the log moves once there are three.

### 3. Serve it and use it

    # mixraid serve d?.img &
    /dev/ublkb0
    # mkfs.ext4 /dev/ublkb0
    # mount /dev/ublkb0 /mnt

`serve` runs in the foreground and prints the device path once it is
there. The order of the files does not matter: each one says which
drive of which pool it is.

To stop: unmount, then

    # mixraid stop 0             # the N of /dev/ublkbN

### 4. Check it

    $ mixraid scrub d?.img
    4096 stripes checked
    repaired: 0 data blocks, 0 parity blocks, 0 checksums; 0 stripes with parity that did not match

`scrub` reads every written stripe, verifies every block against its
checksums and parity against data, and repairs what it can. It exits
non-zero if a stripe could not be restored.

`scrub`, `replace`, `add`, `rebalance` and `remove` work on a pool
whether or not it is being served. If it is, the command hands the job
to the serving process, which does it eight stripes at a time and
answers the device's requests in between; what it prints comes back to
the command. One job runs at a time, and `mixraid cancel FILE...` has
the running one give up at its next pause. Only `shrink` needs the
device stopped.

### 5. Lose a drive, replace it

A pool starts with up to two drives missing: just leave them out.

    # mixraid serve d0.img d1.img d3.img d4.img d5.img     # d2 is gone

Reads rebuild the missing data from parity, and writes carry on. To get
back to full strength, rebuild onto a new file at least as big:

    $ truncate -s 12G new2.img
    $ mixraid replace 2 new2.img d0.img d1.img d3.img d4.img d5.img
    rebuilt 5537 stripes onto new2.img

From then on `new2.img` is drive 2. An interrupted rebuild carries on
the next time the pool is opened with the new file among the others.

**Careful:** opening a pool without one of its drives (`serve`, `scrub`,
`replace`, `add`) records that drive as gone. It cannot simply be
added back afterwards; it has to be rebuilt with `replace`. Name all the
files unless a drive really is lost. A pool missing more drives than it
has parity refuses to open.

A drive that refuses a write or a flush is given up on the spot, as if
it had been left out: the pool carries on without it, and `status` shows
it as `Missing`. If that would leave more drives gone than there is
parity, the drive stays and the write fails instead.

### 6. Add a drive

Give `add` the new file and the pool's files:

    $ truncate -s 12G new.img
    $ mixraid add new.img d?.img
    new.img is drive 5
    moved 8 slabs
    8 slabs moved, 7 wider chunks filled from narrow ones, 2 chunks made
    ...
    grown by 7.98 GiB; grow the filesystem once the pool is served

A full pool has no free space next to the new drive's, and a chunk
needs free slabs on several drives. So `add` first moves slabs from the
old drives onto the new one until free space is even. Then, while a
chunk can be made that is wider than the narrowest in use, it is made,
filled with the data of narrow chunks, and takes their place; the
narrow chunks' slabs are free again. Last, chunks are made of what is
free. They go at the end of the device. A device that is being served
grows there and then (Linux 6.16 or later; else the next time it is
served). The filesystem does not grow by itself:

    # resize2fs /dev/ublkb0          # ext4; xfs_growfs or btrfs
                                     # filesystem resize for the others

With the old chunks repacked, a new drive adds about its own size: a
sixth drive in a pool of five equal ones adds a whole drive, where
chunks left five wide would have let it add two thirds of one. A wide
chunk needs a free slab on every drive it spans to begin with, so a
pool of a few slabs per drive may not have the room to repack.

The data of an address is in another chunk afterwards, which the pool
map records in a table. A pool that has been repacked cannot be opened
by a mixraid from before the table; one that never was still can.

Each slab move, each chunk repacked, and the growth at the end, is
all-or-nothing across a power cut. If `add` is interrupted, `mixraid rebalance` with every file
(the new one too) carries on.

### 7. Take a drive out

Name the drive by its number in `status`:

    $ mixraid remove 2 d?.img
    mixraid: the other drives have too little room for what drive 2 holds.
    Without it the device can be 17154703360 bytes (15.98 GiB) at most; ...

A pool is made full, so the others seldom have room at first. Make the
filesystem smaller, then the device, then try again:

    # umount /mnt; e2fsck -f /dev/ublkb0
    # resize2fs /dev/ublkb0 15G      # ext4; xfs cannot shrink
    # mixraid stop 0
    $ mixraid shrink 17154703360 d?.img
    # mixraid serve d?.img &         # and mount again, if it is to stay in use
    $ mixraid remove 2 d?.img
    drive 2 is out of the pool; its file is no longer part of it

`shrink` forgets what is stored past the new end of the device, so the
filesystem has to be made smaller first, to that size or less.

What the drive held goes to the others: a slab at a time where a drive
has a free one and no slab of the same chunk, else by repacking the
chunk's data into a narrower chunk on the drives that stay. The log's
slabs move too. Free space left at the end is made chunks of.

A drive that is `Missing` can be taken out the same way, in place of
replacing it: what it held is worked out from the others, and the pool
has its full parity again on fewer drives.

Every step is all-or-nothing across a power cut; the same command
carries on. A pool that has had a drive taken out, or that has a fast
drive, cannot be opened by a mixraid from before that.

## Commands

    mixraid plan    [--parity 1|2] [--max-width N] [--log SIZE] [--fast] DRIVE_SIZE...
    mixraid create  [--parity 1|2] [--max-width N] [--log SIZE] [--fast|--slow] FILE...
    mixraid serve   FILE...
    mixraid stop    N
    mixraid scrub   FILE...
    mixraid replace N NEW FILE...
    mixraid add     [--fast|--slow] NEW FILE...
    mixraid rebalance FILE...
    mixraid remove  N FILE...
    mixraid cancel  FILE...
    mixraid shrink  SIZE FILE...
    mixraid status  FILE...

## Durability

mixraid behaves like a disk with a write cache: a write is guaranteed to
survive a power cut once a later flush has returned. Filesystems send
those flushes on `fsync` and on journal commits. After a power cut, the
log is replayed when the pool is next opened, and every stripe is
consistent again: blocks hold either their old or their new contents,
never a mix that parity cannot explain.

Known gap: a power cut and a drive failure at the same moment can turn
an unflushed whole-stripe write into zeros on that drive's part of the
stripe.

## Tests

    cargo test

runs the core on drives in memory: random workloads against a model,
every pair of drives failed, silent corruption, unreadable sectors, lost
writes, and a power cut at every drive operation of several workloads,
during recovery and during a rebuild. The core has no dependencies; the
ublk server is Linux-only.

## Not there yet

- Requests are served one at a time, though each uses the drives at once.
  While a job runs they wait for its current batch of stripes.
- Power-cut tests of jobs that run while requests come in.

The design, as first drafted, is in `docs/design/index.html`. It
predates the code and differs from it in details.

## License

Licensed under either of the Apache License, Version 2.0
([LICENSE-APACHE](LICENSE-APACHE)) or the MIT license
([LICENSE-MIT](LICENSE-MIT)), at your option.

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in this work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
