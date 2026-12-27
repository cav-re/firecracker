# Cav branch

This fork carries the Firecracker changes that Cav Silo nodes run. Each
`cav/<release>` branch is the upstream release tag with the Cav series on
top. The default branch is the one current nodes build.

The series on `cav/v1.16.2` adds:

- the `burrow-display` virtio-gpu and virtio-input devices;
- saving and restoring the nested virtualization state of x86_64 vCPUs;
- a virtio-block device that sends 4 KiB aligned requests to its image
  through an `O_DIRECT` handle, takes requests of many segments in indirect
  descriptor tables, punches discarded ranges out of its image (the VMM
  thread's seccomp filter allows `fallocate` with that mode alone), and has
  a request queue per vCPU (`num_queues`);
- for a drive on the io_uring engine present at boot or restore, a thread per
  request queue with a ring of its own, confined by the VMM thread's seccomp
  filter, which polls its queue for the guest's next requests for `poll_us`
  after completing some; and queues of 512 entries, so that a request carries
  1 MiB;
- `prefault_memory` on a snapshot load, which has the paused vCPUs map the
  guest memory present in the host into KVM's page tables with
  `KVM_PRE_FAULT_MEMORY` before the first resume, sharing the work among
  them. A kernel without the ioctl leaves the guest to fault as before;
- a snapshot without `mem_file_path`, which writes the microVM state only
  and leaves the guest memory of the paused microVM for the caller to save;
- a virtio-block serial, the `VIRTIO_BLK_T_GET_ID` answer, that is the drive's
  `drive_id` rather than one derived from its backing file, so that a guest
  finds a drive by name, as under Cloud Hypervisor;
- fixes backported from upstream releases after v1.16.2: a guest vsock
  connection to a port in the host-initiated range is refused (#6315); a
  snapshot keeps an x86_64 guest's CET state and `MSR_AMD64_VIRT_SPEC_CTRL`
  (#6501); every virtio ring access, indirect descriptor tables included, is
  bounded by the range validated when the queue was set up (#6201); and a
  microVM restored without being resumed runs no device emulation until it is
  resumed (#6563).

## Fuzzing

`fuzz/` holds cargo-fuzz targets for the guest-facing parsers the series adds:
`block` drives the virtio-block device through its request queues (indirect
tables, discard, multiple queues), and `display_gpu` and `display_input` the
virtio-gpu and virtio-input models of `burrow-display`. Run one with
`cargo fuzz run -O -a <target>` from `fuzz/`.

## Version

A build reports the upstream release followed by
`-burrow.<count>+<commit>.snapshot.<format>`, for example
`v1.16.2-burrow.20+0123abcd.snapshot.2`:

- `count` is the number of commits on this branch on top of the upstream tag,
  `CAV_COMMITS` in `src/firecracker/build.rs`;
- `commit` is the first 8 hex digits of the commit the source was taken from.
  `git archive`, and so a GitHub source tarball, writes it into
  `src/firecracker/cav-commit`; a build in a git checkout asks git for `HEAD`;
- `format` is the snapshot format, below.

Setting `FC_EXTRA_VERSION` replaces the suffix. Nodes read the count to tell
which features the binary has, so `CAV_COMMITS` must equal the number of
commits in the series.

## Snapshot format

`SNAPSHOT_FORMAT` in `src/firecracker/build.rs` names the saved state a build
writes and reads. Cav Silo restores a snapshot under any build that reports
the same format, across counts, commits and upstream releases, and under no
other.

The commit that changes saved state raises it by one: the microVM state or any
device's, how the state file is encoded, the layout of the memory file, or
what a snapshot load needs from its caller. When the change also alters what
Firecracker's own state file holds, the same commit raises the major version
of `SNAPSHOT_VERSION` in `src/vmm/src/persist.rs`, so that Firecracker itself
refuses the older state. A rebase onto an upstream release whose saved state
differs from the branch it replaces raises it as well. The format never goes
down and never restarts.

Format 1 is what Cav Silo 0.4.0's Firecracker, `v1.16.2-burrow.2+d01c41fd`,
writes: `SNAPSHOT_VERSION` 12.0.0, with one queue of 256 elements on each block
device and no polling. Format 2, with `SNAPSHOT_VERSION` 13.0.0, adds the
shadow stack pointer of an x86_64 vCPU, from the CET backport, and the poll
time of a block device, which has up to 16 queues of 512 elements. Builds of
format 2 also read a format 1 snapshot (`src/vmm/src/persist/migrate_v12.rs`),
restoring its vCPUs without a shadow stack pointer and its block devices with
their one queue, offered at the queue size of format 2, and no polling, as that
build ran them, so that hosts upgraded from Cav Silo 0.4.0 keep their suspended
microVMs. That reader is removed with format 3. `v1.16.2-cav.7` also wrote
version 12 state, with a block device's poll time, but was never released, and
no build reads it.

## Tags

Each release of the branch is an annotated tag `<release>-cav.<count>`, for
example `v1.16.2-cav.4`, on the last commit of the series. Nodes build from
that tag's source tarball and pin its checksum. A published tag is never
moved: a change is a new commit, a new count and a new tag.

## The burrow-display dependency

`burrow-display` is the display device model and the display socket protocol
shared with burrowd. It is a git dependency on
[cav-re/silo](https://github.com/cav-re/silo) pinned by `rev` in
`src/vmm/Cargo.toml`. When the display protocol or the device model changes in
Cav Silo, bump the `rev` to a pushed commit of it, run
`cargo update -p burrow-display`, and tag a new release of the branch.

## Rebasing onto a new upstream release

1. Fetch the upstream tag and create `cav/<new release>` from it.
2. Cherry-pick the series from the current `cav/` branch in order, resolving
   conflicts commit by commit so that each commit builds.
3. Update `CAV_COMMITS` if the number of commits changed, and raise
   `SNAPSHOT_FORMAT` if the new release changes saved state.
4. Build with `cargo build --release --locked --target
   <arch>-unknown-linux-musl -p firecracker -p jailer`, using the toolchain in
   `rust-toolchain.toml`, and check that `firecracker --version` reports the
   expected suffix.
5. Push the branch, tag it `<new release>-cav.<count>`, push the tag, and make
   the new branch the default.
6. In Burrow, bump the tag and the tarball checksum in `deploy/node.Dockerfile`.
