//! Guest half of shell mounts: the root supervisor binds each stock-mounted
//! shell grant (`/run/marsh/grants/shell/<64 hex>`) at the grant's natural
//! path in the VM's shared mount namespace, and removes that bind again.
//!
//! Runs as root inside the shell VM and answers `Down::Mount`
//! (`marsh_sbx::shell_supervisor`). The selected home is writable by Kit
//! jobs, so nothing under it may steer or hide a root mount:
//!
//! - A bind walks the natural path one directory at a time, each step
//!   refusing symbolic links, goes onto the directory the walk holds open,
//!   and is then proved, by mount ID, to be what the natural path shows.
//! - An unbind finds binds by identity, never by path: `/proc/self/mountinfo`
//!   names every mount of the flat mount's device and root, and each is
//!   detached only after the walk to its mount point proves, by mount ID,
//!   that it is that mount. A renamed directory or a planted link hides none.
//!
//! Effects are reported honestly. A failure before the bind is attached is
//! `Refused`: directories made on the way are not a mount effect, and neither
//! is the removal of a stale bind of an earlier daemon, which no host state
//! tracks. A failure after it that could not be undone is `Uncertain`.

use marsh_sbx::shell_supervisor::{MountOp, MountOutcome};

/// Applies one mount operation. All operations in this process run one at a
/// time, so a bind never races its own unbind.
#[must_use]
pub fn apply(op: &MountOp) -> MountOutcome {
    #[cfg(target_os = "linux")]
    {
        linux::apply(op)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = op;
        MountOutcome::Refused("shell mounts need a Linux VM".into())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{MountOp, MountOutcome};
    use rustix::fd::{AsFd, AsRawFd, OwnedFd};
    use rustix::fs::StatVfsMountFlags;
    use rustix::fs::{
        AtFlags, CWD, Mode, OFlags, ResolveFlags, StatxAttributes, StatxFlags, fstatvfs, mkdirat,
        openat, openat2, statx,
    };
    use rustix::io::Errno;
    use rustix::mount::{
        MountFlags, MoveMountFlags, OpenTreeFlags, UnmountFlags, mount_remount, move_mount,
        open_tree, unmount,
    };
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    const FLAT_PREFIX: &str = "/run/marsh/grants/shell/";
    const FLAT_DIGEST: usize = 64;

    /// One mount operation at a time in this process.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// An early exit: the outcome to report. Only `Refused` and `Uncertain`
    /// travel this way; success is the `Ok` of each step.
    type Step<T> = Result<T, MountOutcome>;

    fn refused<T>(message: String) -> Step<T> {
        Err(MountOutcome::Refused(message))
    }

    fn refusal(message: String) -> MountOutcome {
        MountOutcome::Refused(message)
    }

    pub fn apply(op: &MountOp) -> MountOutcome {
        let _serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A panic leaves the mount table in an unknown state.
        catch_unwind(AssertUnwindSafe(|| run(op))).unwrap_or_else(|_| {
            MountOutcome::Uncertain("the shell mount operation panicked".into())
        })
    }

    fn run(op: &MountOp) -> MountOutcome {
        let done = match op {
            MountOp::Bind {
                flat,
                natural,
                read_only,
            } => bind(flat, natural, *read_only),
            MountOp::Unbind { flat, natural } => unbind(flat, natural),
        };
        done.map_or_else(|outcome| outcome, |()| MountOutcome::Done)
    }

    // ---- validation: no effects -------------------------------------------

    /// `/run/marsh/grants/shell/` plus exactly 64 lowercase hex digits.
    fn parse_flat(flat: &[u8]) -> Step<String> {
        let digest = flat.strip_prefix(FLAT_PREFIX.as_bytes());
        match digest {
            Some(digest)
                if digest.len() == FLAT_DIGEST
                    && digest
                        .iter()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                // ASCII by the check above.
                Ok(String::from_utf8_lossy(flat).into_owned())
            }
            _ => refused(format!(
                "shell grant mount {} is not {FLAT_PREFIX}<{FLAT_DIGEST} lowercase hex>",
                String::from_utf8_lossy(flat)
            )),
        }
    }

    /// An absolute, normalized path other than `/`: no `.`, `..`, empty
    /// component, trailing slash or NUL.
    fn parse_natural(natural: &[u8]) -> Step<Vec<OsString>> {
        let shown = || String::from_utf8_lossy(natural).into_owned();
        let Some(rest) = natural.strip_prefix(b"/") else {
            return refused(format!("natural path {} is not absolute", shown()));
        };
        let mut components = Vec::new();
        for component in rest.split(|byte| *byte == b'/') {
            if component.is_empty() || component == b"." || component == b".." {
                return refused(format!(
                    "natural path {} is not a normalized path below /",
                    shown()
                ));
            }
            if component.contains(&0) {
                return refused("natural path contains a NUL byte".into());
            }
            components.push(OsString::from_vec(component.to_vec()));
        }
        Ok(components)
    }

    // ---- identity ------------------------------------------------------------

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Identity {
        dev_major: u32,
        dev_minor: u32,
        ino: u64,
    }

    #[derive(Clone, Copy, Debug)]
    struct Probe {
        identity: Identity,
        mount_root: bool,
        /// The ID of the mount the directory is on (`mountinfo`'s first field).
        mount_id: u64,
    }

    /// What stands at a natural path, compared with the flat mount.
    #[derive(Debug, Eq, PartialEq)]
    enum Occupant {
        /// No mount root: a plain directory.
        Plain,
        /// The mount root of the flat mount itself: already bound.
        Flat,
        /// The mount root of some other mount.
        Other,
    }

    fn occupant(probe: &Probe, flat: &Identity) -> Occupant {
        if !probe.mount_root {
            Occupant::Plain
        } else if probe.identity == *flat {
            Occupant::Flat
        } else {
            Occupant::Other
        }
    }

    /// `(st_dev, st_ino)`, the mount ID, and whether the directory is a mount
    /// root. Different mounts of one device can share `st_dev`, so the root
    /// attribute is required as well as the identity.
    fn probe(fd: &impl AsFd) -> Step<Probe> {
        let stat = statx(
            fd,
            "",
            AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::INO | StatxFlags::MNT_ID,
        )
        .map_err(|error| refusal(format!("stat directory: {error}")))?;
        if !stat
            .stx_attributes_mask
            .contains(StatxAttributes::MOUNT_ROOT)
            || stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
        {
            return refused("this kernel does not report mount roots and mount IDs".into());
        }
        Ok(Probe {
            identity: Identity {
                dev_major: stat.stx_dev_major,
                dev_minor: stat.stx_dev_minor,
                ino: stat.stx_ino,
            },
            mount_root: stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT),
            mount_id: stat.stx_mnt_id,
        })
    }

    // ---- the walk ---------------------------------------------------------------

    enum WalkError {
        /// A component does not exist (or its parent is not a directory) and
        /// the walk was not allowed to create it.
        Absent,
        Refused(String),
    }

    fn open_dir_beneath(dir: &OwnedFd, component: &OsStr) -> Result<OwnedFd, Errno> {
        // No `NO_XDEV`: the walk must cross into the home bind. Symbolic
        // links (even to a mount) are refused outright.
        openat2(
            dir,
            component,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
    }

    fn refuse_walk(error: Errno, component: &OsStr) -> WalkError {
        let name = component.to_string_lossy();
        match error {
            Errno::LOOP | Errno::XDEV => {
                WalkError::Refused(format!("{name} is a symbolic link, not a directory"))
            }
            Errno::NOTDIR => WalkError::Refused(format!("{name} is not a directory")),
            error => WalkError::Refused(format!("open {name}: {error}")),
        }
    }

    /// Walks `components` below `root` one directory at a time. With `create`
    /// a missing directory is made (`0755`); otherwise it is `Absent`.
    fn walk(root: &OwnedFd, components: &[OsString], create: bool) -> Result<OwnedFd, WalkError> {
        let mut dir = rustix::io::fcntl_dupfd_cloexec(root, 0)
            .map_err(|error| WalkError::Refused(format!("duplicate the root: {error}")))?;
        for component in components {
            let component = component.as_os_str();
            dir = match open_dir_beneath(&dir, component) {
                Ok(next) => next,
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, component, Mode::from_raw_mode(0o755)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => {
                            return Err(WalkError::Refused(format!(
                                "create {}: {error}",
                                component.to_string_lossy()
                            )));
                        }
                    }
                    open_dir_beneath(&dir, component).map_err(|e| refuse_walk(e, component))?
                }
                Err(Errno::NOENT | Errno::NOTDIR) if !create => return Err(WalkError::Absent),
                Err(error) => return Err(refuse_walk(error, component)),
            };
        }
        Ok(dir)
    }

    /// A walk that failed before any bind: the path is not one to bind at.
    fn walk_refusal(error: WalkError) -> MountOutcome {
        match error {
            WalkError::Absent => refusal("the natural path vanished".into()),
            WalkError::Refused(message) => refusal(message),
        }
    }

    fn open_root() -> Step<OwnedFd> {
        openat(
            CWD,
            "/",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| refusal(format!("open /: {error}")))
    }

    /// The flat stock mount, held open: no symbolic link anywhere on its
    /// path, a directory, and a mount root.
    fn open_flat(flat: &str) -> Step<(OwnedFd, Identity)> {
        let fd = openat2(
            CWD,
            flat,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|error| refusal(format!("open shell grant mount {flat}: {error}")))?;
        let probe = probe(&fd)?;
        if !probe.mount_root {
            return refused(format!("{flat} is not a mount root"));
        }
        Ok((fd, probe.identity))
    }

    // ---- mountinfo: binds by identity ------------------------------------------

    /// One `/proc/self/mountinfo` line, reduced to what identifies a mount:
    /// `ID PARENT MAJ:MIN ROOT MOUNTPOINT OPTS [optional...] - FSTYPE SOURCE
    /// SUPEROPTS`.
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct MountEntry {
        id: u64,
        major: u32,
        minor: u32,
        /// Decoded bytes: the path inside the mounted file system.
        root: Vec<u8>,
        /// Decoded bytes: where the mount is attached.
        mount_point: Vec<u8>,
    }

    /// The kernel writes space, tab, newline and backslash in paths as `\040`,
    /// `\011`, `\012` and `\134`. Any three-digit octal escape decodes; a
    /// backslash that starts none is kept as it is.
    fn unescape(field: &str) -> Vec<u8> {
        let bytes = field.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            let octal = bytes
                .get(at + 1..at + 4)
                .filter(|_| bytes[at] == b'\\')
                .filter(|digits| digits.iter().all(|digit| matches!(digit, b'0'..=b'7')))
                .map(|digits| {
                    digits
                        .iter()
                        .fold(0_u32, |value, digit| value * 8 + u32::from(digit - b'0'))
                })
                .and_then(|value| u8::try_from(value).ok());
            if let Some(byte) = octal {
                decoded.push(byte);
                at += 4;
            } else {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
        decoded
    }

    fn parse_mountinfo_line(line: &str) -> Option<MountEntry> {
        let mut fields = line.split(' ');
        let id = fields.next()?.parse().ok()?;
        let _parent = fields.next()?;
        let (major, minor) = fields.next()?.split_once(':')?;
        let root = unescape(fields.next()?);
        let mount_point = unescape(fields.next()?);
        // The options and the `-` that ends the optional fields must follow,
        // or the line is not one the kernel wrote.
        let _options = fields.next()?;
        fields.any(|field| field == "-").then_some(())?;
        Some(MountEntry {
            id,
            major: major.parse().ok()?,
            minor: minor.parse().ok()?,
            root,
            mount_point,
        })
    }

    /// Every mount of the text, or the first line that is not mountinfo: a
    /// table that cannot be read in full proves nothing.
    fn parse_mountinfo(text: &str) -> Result<Vec<MountEntry>, String> {
        text.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                parse_mountinfo_line(line)
                    .ok_or_else(|| format!("unreadable mountinfo line: {line}"))
            })
            .collect()
    }

    fn read_mountinfo() -> Result<Vec<MountEntry>, String> {
        let text = std::fs::read("/proc/self/mountinfo")
            .map_err(|error| format!("read /proc/self/mountinfo: {error}"))?;
        parse_mountinfo(&String::from_utf8_lossy(&text))
    }

    /// Mount points under the directory sbx mounts the flat grants in.
    fn under_flat_directory(mount_point: &[u8]) -> bool {
        mount_point.starts_with(FLAT_PREFIX.as_bytes())
    }

    /// Mounts that show `flat`'s file system tree (same device and root)
    /// anywhere but under the flat directory: the binds made of it. The flat
    /// mount itself is excluded by ID. Other flat mounts are excluded by
    /// where they sit; sbx shares one device across them.
    fn clones_of<'a>(entries: &'a [MountEntry], flat: &MountEntry) -> Vec<&'a MountEntry> {
        entries
            .iter()
            .filter(|entry| {
                entry.id != flat.id
                    && (entry.major, entry.minor, &entry.root)
                        == (flat.major, flat.minor, &flat.root)
                    && !under_flat_directory(&entry.mount_point)
            })
            .collect()
    }

    /// A mount that marsh bound earlier: a clone of some flat mount currently
    /// at `/run/marsh/grants/shell/<64 hex>`. Only marsh binds flat mounts, and
    /// the jobs that can write the home cannot make mounts here.
    fn is_stale_marsh_bind(entries: &[MountEntry], id: u64) -> bool {
        entries
            .iter()
            .filter(|entry| parse_flat(&entry.mount_point).is_ok())
            .any(|flat| clones_of(entries, flat).iter().any(|clone| clone.id == id))
    }

    /// The directory at the clone's mount point, proved by walking to it that
    /// it is the clone itself: same mount ID, and the flat mount's root.
    /// `None` when the walk fails or finds anything else.
    fn open_clone(root: &OwnedFd, clone: &MountEntry, flat: &Identity) -> Option<OwnedFd> {
        let rest = clone.mount_point.strip_prefix(b"/")?;
        let components = rest
            .split(|byte| *byte == b'/')
            .map(|component| OsString::from_vec(component.to_vec()))
            .collect::<Vec<_>>();
        if components.iter().any(|component| {
            let name = component.as_encoded_bytes();
            name.is_empty() || name == b"." || name == b".."
        }) {
            return None;
        }
        let fd = walk(root, &components, false).ok()?;
        let seen = probe(&fd).ok()?;
        (seen.mount_root && seen.mount_id == clone.id && seen.identity == *flat).then_some(fd)
    }

    // ---- bind ---------------------------------------------------------------------

    fn bind(flat: &[u8], natural: &[u8], read_only: bool) -> Step<()> {
        let flat = parse_flat(flat)?;
        let components = parse_natural(natural)?;
        let (flat_dir, flat_identity) = open_flat(&flat)?;
        bind_below(
            &open_root()?,
            &flat_dir,
            &flat_identity,
            &components,
            read_only,
        )
    }

    fn bind_below(
        root: &OwnedFd,
        flat_dir: &OwnedFd,
        flat_identity: &Identity,
        components: &[OsString],
        read_only: bool,
    ) -> Step<()> {
        let target = walk(root, components, true).map_err(walk_refusal)?;
        match occupant(&probe(&target)?, flat_identity) {
            Occupant::Other => {
                detach_stale_bind(&target)?;
                // Whatever was under the stale bind, it must be ours to cover.
                let target = walk(root, components, false).map_err(walk_refusal)?;
                match occupant(&probe(&target)?, flat_identity) {
                    Occupant::Plain => attach(root, components, flat_dir, &target, read_only),
                    _ => refused(
                        "the natural path is still a mount after its stale bind was removed".into(),
                    ),
                }
            }
            // Idempotent. A bind left read-write by an interrupted run must
            // not pass for the read-only one that was asked for.
            Occupant::Flat => {
                if read_only {
                    ensure_read_only(&target)?;
                }
                Ok(())
            }
            Occupant::Plain => attach(root, components, flat_dir, &target, read_only),
        }
    }

    /// Binds the flat mount at `target`, read-only when asked, then proves the
    /// natural path shows that bind: the directory the walk holds sits in the
    /// writable home, where it can be renamed before the bind lands.
    /// Propagation is left alone: the bind is visible VM-wide.
    fn attach(
        root: &OwnedFd,
        components: &[OsString],
        flat_dir: &OwnedFd,
        target: &OwnedFd,
        read_only: bool,
    ) -> Step<()> {
        let tree = clone_onto(flat_dir, target)?;
        if read_only {
            ensure_read_only(&tree)?;
        }
        verify_bound(root, components, &tree)
    }

    /// The natural path must now show the new bind itself: a mount root with
    /// the new mount's ID. Anything else (a renamed or replaced directory on
    /// the way) detaches the bind again: `Refused`, or `Uncertain` when the
    /// detach fails.
    fn verify_bound(root: &OwnedFd, components: &[OsString], tree: &OwnedFd) -> Step<()> {
        let Ok(bound) = probe(tree) else {
            return detach_after(tree, "cannot identify the new bind");
        };
        let shown = walk(root, components, false)
            .ok()
            .and_then(|found| probe(&found).ok());
        match shown {
            Some(seen) if seen.mount_root && seen.mount_id == bound.mount_id => Ok(()),
            _ => detach_after(tree, "the natural path changed while it was being bound"),
        }
    }

    /// Removes the mount on `target` when it is a stale bind of ours: an
    /// earlier daemon's bind of a flat mount that is still mounted, left at a
    /// natural path whose source has since changed. Nothing in this daemon
    /// tracks it, so no host state depends on it. Any other mount is a
    /// foreign mount and is refused.
    fn detach_stale_bind(target: &OwnedFd) -> Step<()> {
        let id = probe(target)?.mount_id;
        let entries = read_mountinfo().map_err(refusal)?;
        if !is_stale_marsh_bind(&entries, id) {
            return refused("the natural path is already a mount of something else".into());
        }
        detach(target).map_err(|error| {
            // Nothing proves what the detach did.
            MountOutcome::Uncertain(format!("unmount a stale bind: {error}"))
        })
    }

    /// A non-recursive clone of the flat mount, attached at `target`. Every
    /// failure here is before the bind exists. The returned descriptor is the
    /// new mount's root.
    fn clone_onto(flat_dir: &OwnedFd, target: &OwnedFd) -> Step<OwnedFd> {
        let tree = open_tree(
            flat_dir,
            "",
            OpenTreeFlags::OPEN_TREE_CLONE
                | OpenTreeFlags::OPEN_TREE_CLOEXEC
                | OpenTreeFlags::AT_EMPTY_PATH,
        )
        .map_err(|error| refusal(format!("open_tree: {error}")))?;
        move_mount(
            &tree,
            "",
            target,
            "",
            MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
        )
        .map_err(|error| refusal(format!("move_mount: {error}")))?;
        Ok(tree)
    }

    fn proc_path(fd: &impl AsRawFd) -> String {
        format!("/proc/self/fd/{}", fd.as_raw_fd())
    }

    /// The per-mount flags the kernel locks: a remount that omits one fails.
    fn preserved(flags: StatVfsMountFlags) -> MountFlags {
        [
            (StatVfsMountFlags::NOSUID, MountFlags::NOSUID),
            (StatVfsMountFlags::NODEV, MountFlags::NODEV),
            (StatVfsMountFlags::NOEXEC, MountFlags::NOEXEC),
            (StatVfsMountFlags::NOATIME, MountFlags::NOATIME),
            (StatVfsMountFlags::NODIRATIME, MountFlags::NODIRATIME),
        ]
        .into_iter()
        .filter(|(seen, _)| flags.contains(*seen))
        .fold(MountFlags::empty(), |all, (_, flag)| all | flag)
    }

    /// Makes the bind whose root is `mount_root` read-only. If that fails the
    /// bind is detached; `Refused` when that restored "not bound", else
    /// `Uncertain`.
    fn ensure_read_only(mount_root: &OwnedFd) -> Step<()> {
        let stat = match fstatvfs(mount_root) {
            Ok(stat) => stat,
            Err(error) => return detach_after(mount_root, &format!("statvfs: {error}")),
        };
        if stat.f_flag.contains(StatVfsMountFlags::RDONLY) {
            return Ok(());
        }
        let flags = MountFlags::BIND | MountFlags::RDONLY | preserved(stat.f_flag);
        match mount_remount(proc_path(mount_root), flags, "") {
            Ok(()) => Ok(()),
            Err(error) => detach_after(mount_root, &format!("remount read-only: {error}")),
        }
    }

    fn detach_after(mount_root: &OwnedFd, reason: &str) -> Step<()> {
        match detach(mount_root) {
            Ok(()) => refused(format!("{reason}; the bind was detached")),
            Err(error) => Err(MountOutcome::Uncertain(format!(
                "{reason}; detaching the bind failed: {error}"
            ))),
        }
    }

    fn detach(mount_root: &OwnedFd) -> Result<(), Errno> {
        unmount(proc_path(mount_root), UnmountFlags::DETACH)
    }

    // ---- unbind ---------------------------------------------------------------------

    /// Detaches every bind of the flat mount. The natural path is validated
    /// and named in messages; it does not find the bind, because a path in the
    /// writable home can be renamed or replaced under it. Done means no
    /// mount of the flat mount's tree remains outside the flat directory,
    /// including when none ever existed.
    fn unbind(flat: &[u8], natural: &[u8]) -> Step<()> {
        let flat = parse_flat(flat)?;
        let natural = String::from_utf8_lossy(natural).into_owned();
        parse_natural(natural.as_bytes())?;
        let (flat_dir, flat_identity) = open_flat(&flat)?;
        let flat_id = probe(&flat_dir)?.mount_id;
        let entries = read_mountinfo().map_err(refusal)?;
        let Some(flat_entry) = entries.iter().find(|entry| entry.id == flat_id) else {
            return refused(format!("{flat} is not in the mount table"));
        };
        let root = open_root()?;
        for clone in clones_of(&entries, flat_entry) {
            // A clone that cannot be proven to be the flat mount's is left
            // alone, and the re-read below reports it.
            if let Some(found) = open_clone(&root, clone, &flat_identity) {
                // A failed detach leaves the clone for the re-read to report.
                let _ = detach(&found);
            }
        }
        let after = read_mountinfo().map_err(|detail| {
            MountOutcome::Uncertain(format!("{detail}; unbinding {natural} is unverified"))
        })?;
        let Some(flat_entry) = after.iter().find(|entry| entry.id == flat_id) else {
            return Err(MountOutcome::Uncertain(format!(
                "{flat} left the mount table while unbinding {natural}"
            )));
        };
        match clones_of(&after, flat_entry).first() {
            None => Ok(()),
            Some(left) => Err(MountOutcome::Uncertain(format!(
                "a bind of {flat} remains at {}",
                String::from_utf8_lossy(&left.mount_point)
            ))),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::symlink;

        fn flat(digits: &str) -> Vec<u8> {
            format!("{FLAT_PREFIX}{digits}").into_bytes()
        }

        fn hex() -> String {
            "0123456789abcdef".repeat(4)
        }

        fn is_refused<T: std::fmt::Debug>(step: &Step<T>) -> bool {
            matches!(step, Err(MountOutcome::Refused(_)))
        }

        #[test]
        fn flat_is_the_exact_prefix_and_64_lowercase_hex() {
            assert_eq!(
                parse_flat(&flat(&hex())).unwrap(),
                format!("{FLAT_PREFIX}{}", hex())
            );
            let upper = hex().to_uppercase();
            for bad in [
                flat(&hex()[..63]),
                flat(&format!("{}0", hex())),
                flat(&upper),
                flat(&format!("{}/", hex())),
                flat(&format!("{}g", &hex()[..63])),
                flat(&format!("../{}", &hex()[..61])),
                format!("/run/marsh/grants/other/{}", hex()).into_bytes(),
                format!("/run/marsh/grants/shell//{}", hex()).into_bytes(),
                hex().into_bytes(),
                Vec::new(),
                [flat(&hex()), b"\0".to_vec()].concat(),
            ] {
                assert!(is_refused(&parse_flat(&bad)), "{bad:?}");
            }
        }

        #[test]
        fn natural_is_absolute_and_normalized_and_not_root() {
            let components = parse_natural(b"/Users/alice/proj").unwrap();
            assert_eq!(components, ["Users", "alice", "proj"].map(OsString::from));
            assert_eq!(
                parse_natural("/Users/ünï".as_bytes()).unwrap().len(),
                2,
                "any non-NUL bytes are a component"
            );
            for bad in [
                &b""[..],
                b"/",
                b"//",
                b"Users/alice",
                b"./Users",
                b"/Users/alice/",
                b"//Users",
                b"/Users//alice",
                b"/Users/./alice",
                b"/Users/../alice",
                b"/Users/alice/..",
                b"/Users/al\0ice",
            ] {
                assert!(is_refused(&parse_natural(bad)), "{bad:?}");
            }
        }

        fn root_of(directory: &std::path::Path) -> OwnedFd {
            openat(
                CWD,
                directory,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap()
        }

        fn components(path: &str) -> Vec<OsString> {
            path.split('/').map(OsString::from).collect()
        }

        fn ino(fd: &OwnedFd) -> u64 {
            probe(fd).unwrap().identity.ino
        }

        #[test]
        fn the_walk_creates_missing_directories_and_finds_them_again() {
            let tree = tempfile::tempdir().unwrap();
            let root = root_of(tree.path());
            let made = walk(&root, &components("Users/alice/proj"), true)
                .ok()
                .unwrap();
            assert!(tree.path().join("Users/alice/proj").is_dir());
            let again = walk(&root, &components("Users/alice/proj"), true)
                .ok()
                .unwrap();
            assert_eq!(
                ino(&made),
                ino(&again),
                "a second walk reuses the directories"
            );
            let found = walk(&root, &components("Users/alice"), false).ok().unwrap();
            assert_ne!(ino(&found), ino(&made));
        }

        #[test]
        fn a_walk_that_may_not_create_reports_absence() {
            let tree = tempfile::tempdir().unwrap();
            std::fs::write(tree.path().join("file"), b"").unwrap();
            let root = root_of(tree.path());
            for path in ["missing", "missing/deeper", "file/below"] {
                assert!(
                    matches!(
                        walk(&root, &components(path), false),
                        Err(WalkError::Absent)
                    ),
                    "{path}"
                );
            }
            assert!(!tree.path().join("missing").exists());
        }

        #[test]
        fn the_walk_refuses_a_symlinked_component_and_creates_nothing_through_it() {
            let tree = tempfile::tempdir().unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            std::fs::create_dir(elsewhere.path().join("proj")).unwrap();
            symlink(elsewhere.path(), tree.path().join("Dev")).unwrap();
            let root = root_of(tree.path());
            for create in [true, false] {
                for path in ["Dev", "Dev/proj", "Dev/new/deeper"] {
                    let Err(WalkError::Refused(message)) = walk(&root, &components(path), create)
                    else {
                        panic!("{path} (create {create}) was not refused");
                    };
                    assert!(message.contains("symbolic link"), "{message}");
                }
            }
            assert!(
                !elsewhere.path().join("new").exists(),
                "nothing made through the link"
            );
            // A link in the middle of a created path stops the creation there.
            std::fs::create_dir(tree.path().join("Users")).unwrap();
            symlink(elsewhere.path(), tree.path().join("Users/alice")).unwrap();
            assert!(matches!(
                walk(&root, &components("Users/alice/proj/x"), true),
                Err(WalkError::Refused(_))
            ));
            assert!(!elsewhere.path().join("proj/x").exists());
        }

        #[test]
        fn a_file_where_a_directory_is_wanted_is_refused_when_creating() {
            let tree = tempfile::tempdir().unwrap();
            std::fs::write(tree.path().join("file"), b"").unwrap();
            let root = root_of(tree.path());
            assert!(matches!(
                walk(&root, &components("file/below"), true),
                Err(WalkError::Refused(_))
            ));
        }

        #[test]
        fn a_plain_directory_is_not_a_mount_root_and_is_never_taken_for_a_clone() {
            let tree = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(tree.path().join("Users/alice")).unwrap();
            let root = root_of(tree.path());
            let found = walk(&root, &components("Users/alice"), false).ok().unwrap();
            let seen = probe(&found).unwrap();
            assert!(!seen.mount_root);
            // Even with the right ID and identity, a directory that is not a
            // mount root is not a clone; nothing is created by looking.
            let clone = MountEntry {
                id: seen.mount_id,
                major: seen.identity.dev_major,
                minor: seen.identity.dev_minor,
                root: b"/".to_vec(),
                mount_point: b"/Users/alice".to_vec(),
            };
            assert!(open_clone(&root, &clone, &seen.identity).is_none());
        }

        #[test]
        fn what_stands_at_the_natural_path_decides_the_bind() {
            let flat = Identity {
                dev_major: 8,
                dev_minor: 1,
                ino: 2,
            };
            let at = |identity, mount_root| {
                occupant(
                    &Probe {
                        identity,
                        mount_root,
                        mount_id: 0,
                    },
                    &flat,
                )
            };
            let other = Identity { ino: 3, ..flat };
            assert_eq!(at(flat, true), Occupant::Flat);
            assert_eq!(at(other, true), Occupant::Other);
            assert_eq!(
                at(
                    Identity {
                        dev_minor: 2,
                        ..flat
                    },
                    true
                ),
                Occupant::Other,
                "the same inode number on another device is another mount"
            );
            // A directory that merely shares the flat root's identity (the
            // bind's own underlying directory is not one) is not a mount root.
            assert_eq!(at(flat, false), Occupant::Plain);
            assert_eq!(at(other, false), Occupant::Plain);
        }

        #[test]
        fn a_flat_path_that_is_not_a_mount_is_refused_before_anything_is_made() {
            let outcome = apply(&MountOp::Bind {
                flat: flat(&hex()),
                natural: b"/marsh-test-never-created/proj".to_vec(),
                read_only: false,
            });
            assert!(matches!(outcome, MountOutcome::Refused(_)), "{outcome:?}");
            assert!(!std::path::Path::new("/marsh-test-never-created").exists());
            let outcome = apply(&MountOp::Unbind {
                flat: flat(&hex()),
                natural: b"/marsh-test-never-created/proj".to_vec(),
            });
            assert!(matches!(outcome, MountOutcome::Refused(_)), "{outcome:?}");
            let invalid = apply(&MountOp::Bind {
                flat: flat(&hex()),
                natural: b"/".to_vec(),
                read_only: false,
            });
            assert!(matches!(invalid, MountOutcome::Refused(_)));
        }

        // ---- mountinfo ---------------------------------------------------------

        const FLAT_A: &str = "/run/marsh/grants/shell/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const FLAT_B: &str = "/run/marsh/grants/shell/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        fn entry(id: u64, device: (u32, u32), root: &str, mount_point: &str) -> MountEntry {
            MountEntry {
                id,
                major: device.0,
                minor: device.1,
                root: root.as_bytes().to_vec(),
                mount_point: mount_point.as_bytes().to_vec(),
            }
        }

        /// A mount table: flat A (id 40) and its binds, flat B (id 41) on the
        /// same device with another root, and unrelated mounts.
        fn table() -> Vec<MountEntry> {
            vec![
                entry(20, (0, 21), "/", "/"),
                entry(40, (0, 55), "/a", FLAT_A),
                entry(41, (0, 55), "/b", FLAT_B),
                entry(50, (0, 55), "/a", "/Users/alice"),
                entry(51, (0, 55), "/a", "/Users/alice/proj"),
                entry(52, (0, 55), "/b", "/Users/bob"),
                entry(60, (0, 22), "/a", "/mnt/other-device"),
            ]
        }

        #[test]
        fn mountinfo_lines_parse_with_optional_fields_and_escapes() {
            let text = [
                "36 25 0:32 / /run/marsh/grants/shell/x rw,relatime shared:5 master:2 - virtiofs share rw",
                "37 25 8:1 /with\\040space\\011tab\\012nl\\134slash /mnt/a\\040b rw - ext4 /dev/vda1 rw",
                "38 25 0:40 /dir\\040(deleted) /Users/x ro,nosuid - virtiofs share rw",
                "39 25 0:41 / /plain rw - tmpfs tmpfs rw",
                "",
            ]
            .join("\n");
            let parsed = parse_mountinfo(&text).unwrap();
            assert_eq!(
                parsed,
                [
                    entry(36, (0, 32), "/", "/run/marsh/grants/shell/x"),
                    entry(37, (8, 1), "/with space\ttab\nnl\\slash", "/mnt/a b"),
                    entry(38, (0, 40), "/dir (deleted)", "/Users/x"),
                    entry(39, (0, 41), "/", "/plain"),
                ]
            );
        }

        #[test]
        fn a_table_that_cannot_be_read_in_full_is_an_error() {
            for bad in [
                "x 25 0:32 / /a rw - tmpfs t rw",
                "36 25 032 / /a rw - tmpfs t rw",
                "36 25 0:32 / /a",
                "36 25 0:32 / /a rw tmpfs t rw",
                "36",
            ] {
                assert!(parse_mountinfo(bad).is_err(), "{bad}");
            }
            // An escape that is not three octal digits is kept as written.
            assert_eq!(unescape("a\\9zb\\4"), b"a\\9zb\\4");
            assert_eq!(unescape("\\400"), b"\\400", "no byte above 255");
        }

        #[test]
        fn clones_share_device_and_root_and_exclude_the_flat_directory_and_itself() {
            let entries = table();
            let ids = |flat: &MountEntry| {
                clones_of(&entries, flat)
                    .into_iter()
                    .map(|clone| clone.id)
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&entries[1]), [50, 51], "flat A: its binds only");
            assert_eq!(ids(&entries[2]), [52], "flat B: not A's, same device");
            // The root of a file system seen by another flat mount of the
            // same tree is a flat mount, not a bind.
            let mut twin = table();
            twin.push(entry(42, (0, 55), "/a", FLAT_B));
            assert_eq!(
                clones_of(&twin, &twin[1]).len(),
                2,
                "a second flat mount of the same tree is no bind"
            );
        }

        #[test]
        fn a_stale_marsh_bind_is_a_clone_of_a_mounted_flat_mount() {
            let entries = table();
            for id in [50, 51, 52] {
                assert!(is_stale_marsh_bind(&entries, id), "{id}");
            }
            for id in [20, 40, 41, 60, 999] {
                assert!(!is_stale_marsh_bind(&entries, id), "{id} is not a bind");
            }
            // Once its flat mount is gone nothing identifies a bind of it.
            let mut gone = table();
            gone.retain(|entry| entry.id != 40);
            assert!(!is_stale_marsh_bind(&gone, 50));
            assert!(is_stale_marsh_bind(&gone, 52), "flat B is still mounted");
            // A lookalike under the flat directory that is not a flat path.
            let mut odd = table();
            odd.push(entry(70, (0, 23), "/z", "/run/marsh/grants/shell/not-hex"));
            odd.push(entry(71, (0, 23), "/z", "/Users/z"));
            assert!(!is_stale_marsh_bind(&odd, 71));
        }

        #[test]
        fn read_only_keeps_the_locked_flags_it_found() {
            let seen = StatVfsMountFlags::NOSUID
                | StatVfsMountFlags::NODEV
                | StatVfsMountFlags::NOEXEC
                | StatVfsMountFlags::RDONLY
                | StatVfsMountFlags::RELATIME;
            assert_eq!(
                preserved(seen),
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC
            );
            assert_eq!(preserved(StatVfsMountFlags::empty()), MountFlags::empty());
        }
    }
}
