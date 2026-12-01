//! Garbage collection of this daemon's own VMs (`marsh gc`,
//! docs/troubleshooting.md "Removing VMs"). Only VMs this daemon's ownership
//! map records, with their recorded UUID, are ever removed; a `marsh-` VM it
//! does not record is listed as not ours and left alone.
//!
//! Deliberately narrow: a recorded VM is removed only when stock SBX lists it
//! **stopped** (so no container of this or an earlier daemon runs in it), it
//! is not quarantined, no job recorded on it is unfinished or
//! cleanup-uncertain, no job reserved it, no mount or attached-shell pin holds
//! it, it is not finishing a Kit change, and it is either superseded (no
//! registered command runs its Kit any more, or a shell VM of an older
//! selector) or unused for `vm_idle_days` (default 3; the next use creates it
//! again). Every condition is checked again where it is enforced: the store
//! claims the worker atomically (`DaemonStore::begin_automatic_retire`), and
//! marsh-sbx lists the VM afresh under its transition fence before removing
//! it. A running VM is never removed here; `marsh reset` or `marsh stop` does
//! that. Passes run when the daemon starts, then hourly.

use super::{StockDaemonBackend, backend_error, kit_auto_update, kit_lifecycle, unix_millis};
use marsh_daemon::{DaemonError, DaemonStore, ImageGcEntry, VmGcEntry, VmGcReport, VmGcStatus};
use marsh_sbx::{RecordedVm, StockImage, VmPurpose};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

const RECORD_FILE: &str = "vm-gc.json";
/// Key in `$MARSH_HOME/config.json`, written by `marsh config vm-idle-days`.
const CONFIG_KEY: &str = "vm_idle_days";
const DEFAULT_IDLE_DAYS: u64 = 3;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const PASS_INTERVAL_MS: u64 = 60 * 60 * 1000;
const IMAGE_GRACE_MS: u64 = 10 * 60 * 1000;
const MAX_RECENT: usize = 20;
const MAX_KNOWN_REPOS: usize = 256;
const MAX_KNOWN_IMAGES: usize = 512;
const MAX_RECORD_BYTES: u64 = 256 * 1024;
const REMOVAL_TIMEOUT: Duration = Duration::from_mins(5);
const IMAGE_REMOVAL_TIMEOUT: Duration = Duration::from_mins(2);
const SHELL_LOCAL_REPO: &str = "docker.io/library/marsh-shell-local";

/// What garbage collection remembers between daemon runs: removals (for
/// `marsh status`), when this marsh last saw each of its VMs used, and the
/// image repositories and digests this home has used so superseded images can
/// still be removed after updates and uninstalls.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<VmGcEntry>,
    /// VM name to the last time a job or shell of this marsh used it, or the
    /// first time a pass saw it with no other record of its use.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub used: BTreeMap<String, u64>,
    /// Kit and shell image repositories this home has used.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub known_repos: BTreeSet<String>,
    /// Exact `sha256:` image digests this home created or observed (including
    /// local Kit builds such as `sbx-kit-src:*`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub known_images: BTreeSet<String>,
    /// Images removed recently, oldest first (for `marsh status`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_images: Vec<ImageGcEntry>,
}

pub(crate) fn read(control_home: &Path) -> Record {
    let path = control_home.join(RECORD_FILE);
    if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
        return Record::default();
    }
    let mut bytes = Vec::new();
    let read = fs::File::open(&path)
        .and_then(|file| file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes));
    if read.is_err() || bytes.len() as u64 > MAX_RECORD_BYTES {
        return Record::default();
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write(control_home: &Path, record: &Record) -> Result<(), DaemonError> {
    let mut bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| DaemonError::InvalidState(error.to_string()))?;
    bytes.push(b'\n');
    let mut temporary = tempfile::NamedTempFile::new_in(control_home)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(control_home.join(RECORD_FILE))
        .map_err(|error| error.error)?;
    Ok(())
}

/// `vm_idle_days` from the scope's `config.json`: 0 is off; anything
/// unreadable is the default.
pub(crate) fn idle_days(scope_root: Option<&Path>) -> u64 {
    scope_root
        .and_then(|root| fs::read(root.join("config.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|config| config.get(CONFIG_KEY).and_then(serde_json::Value::as_u64))
        .filter(|days| *days <= 365)
        .unwrap_or(DEFAULT_IDLE_DAYS)
}

/// Unix milliseconds of an RFC 3339 time (stock's `last_used_at`).
pub(crate) fn utc_millis(text: &str) -> Option<u64> {
    u64::try_from(marsh_sbx::rfc3339_unix_nanos(text)? / 1_000_000).ok()
}

/// Why a chosen VM was not removed after all.
pub(crate) enum Removal {
    /// The enforcing check found it in use (or it started meanwhile).
    Kept(String),
    Failed(String),
}

/// What a pass knows about one recorded VM.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // Independent facts about one VM.
pub(crate) struct Candidate {
    pub purpose: VmPurpose,
    /// A registered command's Kit, the shell VM, or a live session's.
    pub current: bool,
    /// Why something still uses it, if it does.
    pub in_use: Option<String>,
    pub quarantined: bool,
    pub running: bool,
    pub last_used_ms: Option<u64>,
}

/// How long a VM may go unused, in ms (0 is forever): `MARSH_VM_IDLE_SECONDS`
/// at daemon launch (for tests), else `idle_days`.
pub(crate) fn idle_limit_ms(environment: Option<&str>, idle_days: u64) -> u64 {
    environment
        .and_then(|seconds| seconds.trim().parse::<u64>().ok())
        .map_or(idle_days * DAY_MS, |seconds| seconds.saturating_mul(1000))
}

fn describe_idle(ms: u64) -> String {
    let (count, unit) = match ms {
        ms if ms >= DAY_MS => (ms / DAY_MS, "day"),
        ms if ms >= 60 * 60 * 1000 => (ms / (60 * 60 * 1000), "hour"),
        ms if ms >= 60_000 => (ms / 60_000, "minute"),
        ms => (ms / 1000, "second"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// How long a newly-pulled image is kept before GC can remove it, so an
/// in-flight `sbx create` in another scope never loses an image before its
/// container is registered: ten minutes, shortened by `MARSH_VM_IDLE_SECONDS`
/// in tests when positive.
pub(crate) fn image_grace_ms(environment: Option<&str>) -> u64 {
    match environment.and_then(|seconds| seconds.trim().parse::<u64>().ok()) {
        Some(seconds) if seconds > 0 => seconds.saturating_mul(1000).min(IMAGE_GRACE_MS),
        _ => IMAGE_GRACE_MS,
    }
}

fn valid_sha256_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Split an OCI reference or bare digest into `(repository, digest)`.
/// Handles `repo@sha256:...`, `repo:tag@sha256:...`, `repo:tag`, and
/// bare `sha256:...` digests.
pub(crate) fn parse_image_ref(reference: &str) -> (Option<String>, Option<String>) {
    let trimmed = reference.trim();
    if valid_sha256_digest(trimmed) {
        return (None, Some(trimmed.to_owned()));
    }
    let (head, digest) = match trimmed.rsplit_once('@') {
        Some((head, digest)) if valid_sha256_digest(digest) => (head, Some(digest.to_owned())),
        _ => (trimmed, None),
    };
    if head.is_empty() || head.starts_with('/') {
        return (None, digest);
    }
    // Only strip `:tag` after the last `/` so registry ports (`host:5000/...`)
    // stay intact.
    let repo = if let Some((prefix, leaf)) = head.rsplit_once('/') {
        let leaf = leaf.split_once(':').map_or(leaf, |(name, _)| name);
        if leaf.is_empty() {
            None
        } else {
            Some(format!("{prefix}/{leaf}"))
        }
    } else {
        let name = head.split_once(':').map_or(head, |(name, _)| name);
        (!name.is_empty()).then(|| name.to_owned())
    };
    (repo, digest)
}

/// Whether `name` is an internal/digest reference marsh or stock SBX creates,
/// rather than a user-tagged template (e.g. `sbx template save myimage:v1`).
fn is_managed_image_name(name: &str) -> bool {
    if let Some((head, digest)) = name.rsplit_once('@') {
        if valid_sha256_digest(digest) {
            let leaf = head.rsplit_once('/').map_or(head, |(_, leaf)| leaf);
            return !leaf.contains(':');
        }
        return false;
    }
    if name.starts_with("docker.io/library/sandbox-kit-assembled:")
        || name.starts_with("sandbox-kit-assembled:")
        || name.starts_with("docker.io/library/sbx-kit-src:")
        || name.starts_with("sbx-kit-src:")
    {
        return true;
    }
    if let Some(hex) = name.strip_prefix("docker.io/library/marsh-shell-local:sha256-") {
        return hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    false
}

/// Display name for an image in `marsh gc` output: prefer the real repository
/// reference over stock SBX's internal `sandbox-kit-assembled:*` alias.
pub(crate) fn image_display_name(image: &StockImage) -> String {
    if let Some(name) = image.names.iter().find(|name| {
        !name.starts_with("docker.io/library/sandbox-kit-assembled:")
            && !name.starts_with("sandbox-kit-assembled:")
    }) {
        return name.clone();
    }
    image
        .names
        .first()
        .cloned()
        .unwrap_or_else(|| image.id.clone())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ImageDecision {
    NotOurs,
    Keep(String),
    Remove(String),
}

/// Decide whether stock SBX image `image` belongs to this marsh home and can
/// be removed. Pure decision; `StockSbx::remove_unused_image` re-checks
/// `containers == 0` right before calling `sbx template rm --force`.
pub(crate) fn decide_image(
    image: &StockImage,
    known_repos: &BTreeSet<String>,
    known_images: &BTreeSet<String>,
    protected: &BTreeMap<String, String>,
    shell_repo: Option<&str>,
    now_ms: u64,
    grace_ms: u64,
) -> ImageDecision {
    let mut matched_repo = None;
    let mut matched_shell_local = false;
    for name in &image.names {
        if let Some((head, digest)) = name.rsplit_once('@') {
            if valid_sha256_digest(digest)
                && !head
                    .rsplit_once('/')
                    .map_or(head, |(_, leaf)| leaf)
                    .contains(':')
                && known_repos.contains(head)
            {
                matched_repo = Some(head);
            }
        } else if name.starts_with("docker.io/library/marsh-shell-local:sha256-")
            && known_repos.contains(SHELL_LOCAL_REPO)
        {
            matched_shell_local = true;
        }
    }
    let ours = matched_repo.is_some() || matched_shell_local || known_images.contains(&image.id);
    if !ours {
        return ImageDecision::NotOurs;
    }
    if image.containers > 0 {
        return ImageDecision::Keep(if image.containers == 1 {
            "in use by a VM".into()
        } else {
            format!("in use by {} VMs", image.containers)
        });
    }
    if let Some(reason) = protected.get(&image.id) {
        return ImageDecision::Keep(reason.clone());
    }
    if image.names.iter().any(|name| !is_managed_image_name(name)) {
        return ImageDecision::Keep("carries another tag".into());
    }
    let Some(created_ms) = image.created_at.as_deref().and_then(utc_millis) else {
        return ImageDecision::Keep("no creation time reported".into());
    };
    if now_ms.saturating_sub(created_ms) < grace_ms {
        return ImageDecision::Keep("created recently; kept in case a create is in flight".into());
    }
    let is_shell = matched_shell_local || matched_repo.is_some_and(|repo| shell_repo == Some(repo));
    ImageDecision::Remove(if is_shell {
        "superseded shell image".into()
    } else {
        "superseded Kit image".into()
    })
}

/// `Ok(reason)`: remove it; `Err(reason)`: keep it. `idle_ms` 0 keeps idle VMs.
pub(crate) fn decide(vm: &Candidate, now_ms: u64, idle_ms: u64) -> Result<String, String> {
    if vm.purpose == VmPurpose::Services {
        return Err("a Docker VM holds a project's data: only `marsh docker rm` removes it".into());
    }
    if vm.quarantined {
        return Err(
            "quarantined: automatic recovery or `marsh workers reset KIT` removes it".into(),
        );
    }
    if let Some(reason) = &vm.in_use {
        return Err(reason.clone());
    }
    if vm.running {
        return Err(
            "running: garbage collection removes only stopped VMs (`marsh reset` removes it)"
                .into(),
        );
    }
    if !vm.current {
        return Ok(match vm.purpose {
            VmPurpose::Kit => "superseded: no command runs this Kit any more".into(),
            VmPurpose::Shell => "superseded: an older shell VM".into(),
            VmPurpose::Services => unreachable!("decided above"),
        });
    }
    let Some(last) = vm.last_used_ms else {
        return Err("no record of its last use yet".into());
    };
    let idle = now_ms.saturating_sub(last);
    if idle_ms > 0 && idle >= idle_ms {
        return Ok(format!(
            "unused for {}; the next use creates it again",
            describe_idle(idle)
        ));
    }
    Err("in use within its idle limit".into())
}

fn record_image_ref(repos: &mut BTreeSet<String>, images: &mut BTreeSet<String>, reference: &str) {
    let (repo, digest) = parse_image_ref(reference);
    if let Some(repo) = repo {
        repos.insert(repo);
    }
    if let Some(digest) = digest {
        images.insert(digest);
    }
}

struct ImageGcInputs {
    known_repos: BTreeSet<String>,
    known_images: BTreeSet<String>,
    protected: BTreeMap<String, String>,
    shell_repo: Option<String>,
}

struct ImageGcOutcome {
    images: Vec<ImageGcEntry>,
    cache_report: marsh_sbx::CachePruneReport,
    known_repos: BTreeSet<String>,
    known_images: BTreeSet<String>,
    present_ids: Option<BTreeSet<String>>,
}

impl StockDaemonBackend {
    fn gc_idle_days(&self) -> u64 {
        idle_days(
            self.auto_update
                .as_ref()
                .map(|auto| auto.scope_root.as_path()),
        )
    }

    /// A job or shell of this marsh used `vm` now. Written at most every ten
    /// minutes per VM: the record is advisory.
    pub(super) fn note_vm_used(&self, vm: &str) {
        let now = unix_millis(SystemTime::now());
        let mut used = self
            .vm_used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if used
            .get(vm)
            .is_some_and(|last| now.saturating_sub(*last) < 10 * 60 * 1000)
        {
            return;
        }
        used.insert(vm.to_owned(), now);
        drop(used);
        let _guard = self
            .vm_gc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut record = read(&self.config.control_home);
        record.used.insert(vm.to_owned(), now);
        let _ = write(&self.config.control_home, &record);
    }

    /// Record an image reference or `sha256:` digest this home used, so later
    /// GC passes can remove it once superseded even after the Kit is updated
    /// or uninstalled. Writes at most once per newly seen image per daemon run.
    pub(super) fn note_image_used(&self, reference_or_digest: &str) {
        let (repo, digest) = parse_image_ref(reference_or_digest);
        if repo.is_none() && digest.is_none() {
            return;
        }
        {
            let mut seen = self
                .vm_images
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !seen.insert(reference_or_digest.to_owned()) {
                return;
            }
        }
        let _guard = self
            .vm_gc_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut record = read(&self.config.control_home);
        let mut changed = false;
        if let Some(repo) = repo
            && record.known_repos.len() < MAX_KNOWN_REPOS
        {
            changed |= record.known_repos.insert(repo);
        }
        if let Some(digest) = digest
            && record.known_images.len() < MAX_KNOWN_IMAGES
        {
            changed |= record.known_images.insert(digest);
        }
        if changed {
            let _ = write(&self.config.control_home, &record);
        }
    }

    /// Wake the next background pass to run GC immediately (e.g., right after
    /// retiring a superseded Kit VM so its old image is reclaimed without
    /// waiting for the hourly timer or a manual `marsh gc`).
    pub(super) fn schedule_gc_now(&self) {
        self.vm_gc_due_ms
            .store(0, std::sync::atomic::Ordering::Release);
    }

    /// The background pass: at the daemon's start, then hourly.
    pub(super) fn gc_pass(&self, store: &DaemonStore, now_ms: u64) {
        let due = &self.vm_gc_due_ms;
        if now_ms < due.load(std::sync::atomic::Ordering::Acquire)
            || store.lifecycle_active()
            || self.sbx.removed_executable().is_some()
        {
            return;
        }
        due.store(
            now_ms.saturating_add(PASS_INTERVAL_MS),
            std::sync::atomic::Ordering::Release,
        );
        if let Err(error) = self.collect_vms(store, now_ms, false) {
            eprintln!("marshd: VM garbage collection: {error}");
        }
    }

    /// `marsh gc [--dry-run]`.
    pub(super) fn gc_now(
        &self,
        dry_run: bool,
        store: &DaemonStore,
    ) -> Result<VmGcReport, DaemonError> {
        self.collect_vms(store, unix_millis(SystemTime::now()), dry_run)
    }

    pub(super) fn gc_status(&self) -> VmGcStatus {
        let record = read(&self.config.control_home);
        VmGcStatus {
            idle_days: self.gc_idle_days(),
            last_pass_unix_ms: record.last_pass_unix_ms,
            recent: record.recent,
            recent_images: record.recent_images,
        }
    }

    /// Repositories and exact digests owned by this home, plus currently
    /// protected digests (`digest -> kept reason`) and this home's shell repo.
    fn image_gc_inputs(&self, record: &Record) -> ImageGcInputs {
        let mut known_repos = record.known_repos.clone();
        let mut known_images = record.known_images.clone();
        let mut protected = BTreeMap::new();
        self.collect_registered_and_historical_images(
            &mut known_repos,
            &mut known_images,
            &mut protected,
        );
        let shell_repo = self.collect_shell_and_in_flight_images(
            &mut known_repos,
            &mut known_images,
            &mut protected,
        );
        ImageGcInputs {
            known_repos,
            known_images,
            protected,
            shell_repo,
        }
    }

    fn collect_registered_and_historical_images(
        &self,
        known_repos: &mut BTreeSet<String>,
        known_images: &mut BTreeSet<String>,
        protected: &mut BTreeMap<String, String>,
    ) {
        for name in self.command_names() {
            if let Ok(kit) = self.registered_kit(&name) {
                let identity = kit.workload.identity();
                record_image_ref(known_repos, known_images, identity);
                if let (_, Some(digest)) = parse_image_ref(identity) {
                    protected.insert(digest, "current Kit image".into());
                }
            }
        }
        for ready in self
            .ready_kits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            record_image_ref(known_repos, known_images, ready.job_image().as_str());
            if let (_, Some(digest)) = parse_image_ref(ready.job_image().as_str()) {
                protected
                    .entry(digest)
                    .or_insert_with(|| "current Kit image".into());
            }
        }
        for kit in self.packaged.values() {
            record_image_ref(known_repos, known_images, kit.workload.identity());
        }
        if self.packaged.contains_key("claude") || self.packaged.contains_key("pi") {
            for repo in marsh_contracts::builtin_kits::RETIRED_IMAGE_REPOSITORIES {
                known_repos.insert((*repo).to_owned());
            }
        }
        if let Ok(sources) = kit_lifecycle::read_sources(&self.config.control_home) {
            for tag in sources.values() {
                record_image_ref(known_repos, known_images, &tag.to_string());
            }
        }
        let updates = kit_auto_update::read(&self.config.control_home);
        for update in &updates.recent {
            record_image_ref(known_repos, known_images, &update.from);
            record_image_ref(known_repos, known_images, &update.to);
        }
        for target in updates.automatic.values() {
            record_image_ref(known_repos, known_images, target);
        }
    }

    fn collect_shell_and_in_flight_images(
        &self,
        known_repos: &mut BTreeSet<String>,
        known_images: &mut BTreeSet<String>,
        protected: &mut BTreeMap<String, String>,
    ) -> Option<String> {
        let (shell_repo, shell_digest) = parse_image_ref(self.config.shell.image.as_str());
        if let Some(repo) = &shell_repo {
            known_repos.insert(repo.clone());
        }
        if let Some(digest) = shell_digest {
            known_images.insert(digest.clone());
            protected.insert(digest, "current shell image".into());
        }
        for draining in self
            .draining_kits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            let identity = draining.spec.workload_kit.identity();
            record_image_ref(known_repos, known_images, identity);
            if let (_, Some(digest)) = parse_image_ref(identity) {
                protected
                    .entry(digest)
                    .or_insert_with(|| "finishing a Kit change".into());
            }
        }
        for spec in self.remembered_ephemeral_kits() {
            let identity = spec.workload_kit.identity();
            record_image_ref(known_repos, known_images, identity);
            if let (_, Some(digest)) = parse_image_ref(identity) {
                protected
                    .entry(digest)
                    .or_insert_with(|| "an ephemeral-home session's Kit image".into());
            }
        }
        for (_, key) in self.sbx.recorded_ownership_keys() {
            let base = key
                .split_once(":ephemeral:")
                .map_or(key.as_str(), |(head, _)| head);
            if let (_, Some(digest)) = parse_image_ref(base) {
                known_images.insert(digest.clone());
                protected
                    .entry(digest)
                    .or_insert_with(|| "in use by a recorded VM or pending create".into());
            }
        }
        shell_repo
    }

    fn collect_images(
        &self,
        record: &Record,
        now_ms: u64,
        dry_run: bool,
    ) -> Result<ImageGcOutcome, DaemonError> {
        let grace_ms = image_grace_ms(self.vm_idle_override.as_deref());
        let ImageGcInputs {
            known_repos,
            known_images,
            protected,
            shell_repo,
        } = self.image_gc_inputs(record);
        let protected_keys = protected.keys().cloned().collect::<BTreeSet<_>>();
        let stock_images = self.sbx.list_images().map_err(backend_error)?;
        let mut images = Vec::new();
        let present_ids = stock_images.as_ref().map(|rows| {
            rows.iter()
                .map(|image| image.id.clone())
                .collect::<BTreeSet<_>>()
        });
        if let Some(stock_images) = stock_images {
            for image in &stock_images {
                let decision = decide_image(
                    image,
                    &known_repos,
                    &known_images,
                    &protected,
                    shell_repo.as_deref(),
                    now_ms,
                    grace_ms,
                );
                let (action, reason) = match decision {
                    ImageDecision::NotOurs => continue,
                    ImageDecision::Keep(reason) => ("kept", reason),
                    ImageDecision::Remove(reason) if dry_run => ("would_remove", reason),
                    ImageDecision::Remove(reason) => {
                        let deadline = Instant::now() + IMAGE_REMOVAL_TIMEOUT;
                        match self.sbx.remove_unused_image(&image.id, deadline) {
                            Ok(true) => ("removed", reason),
                            Ok(false) => continue,
                            Err(marsh_sbx::SbxError::ActiveWorkerState(_)) => {
                                ("kept", "a VM started using it".into())
                            }
                            Err(error) => (
                                "failed",
                                format!("{reason}; not removed: {}", backend_error(error)),
                            ),
                        }
                    }
                };
                images.push(ImageGcEntry {
                    id: image.id.clone(),
                    name: image_display_name(image),
                    action: action.into(),
                    reason,
                    size_bytes: image.size,
                    unique_bytes: image.unique_size,
                    unix_ms: now_ms,
                });
            }
        }
        let cache_report = self.sbx.prune_superseded_kit_image_cache(
            &known_repos,
            &known_images,
            &protected_keys,
            Duration::from_millis(grace_ms),
            dry_run,
        );
        Ok(ImageGcOutcome {
            images,
            cache_report,
            known_repos,
            known_images,
            present_ids,
        })
    }

    /// The VM names in use by registered commands and sessions now, by Kit
    /// identity or shell selector.
    fn current_vms(&self, live: &BTreeSet<String>) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut kits = BTreeSet::new();
        for name in self.command_names() {
            let Some(identity) = self
                .registered_kit(&name)
                .ok()
                .and_then(|kit| kit.workload.capture_generation().ok())
                .map(|kit| kit.identity().to_owned())
            else {
                continue;
            };
            if let Some(vm) = self.sbx.recorded_vm_name(VmPurpose::Kit, &identity) {
                kits.insert(vm);
            }
        }
        let mut shells = BTreeSet::from([self.config.shell.name.clone()]);
        for session in live {
            shells.extend(
                self.sbx
                    .recorded_vm_name(VmPurpose::Shell, &format!("ephemeral:{session}")),
            );
        }
        (kits, shells)
    }

    #[allow(clippy::too_many_lines)] // One pass: observe, decide, act, record.
    fn collect_vms(
        &self,
        store: &DaemonStore,
        now_ms: u64,
        dry_run: bool,
    ) -> Result<VmGcReport, DaemonError> {
        let _pass = self
            .vm_gc_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let idle_days = self.gc_idle_days();
        let idle_ms = idle_limit_ms(self.vm_idle_override.as_deref(), idle_days);
        let (recorded, foreign) = self.sbx.recorded_vms().map_err(backend_error)?;
        let live = store.attached_session_ids();
        let (current_kits, current_shells) = self.current_vms(&live);
        let draining = self
            .draining_kits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        let ephemeral = self
            .remembered_ephemeral_kits()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<BTreeSet<_>>();
        let mut record = {
            let _guard = self
                .vm_gc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            read(&self.config.control_home)
        };
        let mut entries = Vec::new();
        let mut first_seen = Vec::new();
        for vm in &recorded {
            let reported = vm.last_used_at.as_deref().and_then(utc_millis);
            let ours = record.used.get(&vm.name).copied().max(
                self.vm_used
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&vm.name)
                    .copied(),
            );
            let last_used_ms = reported.max(ours);
            if last_used_ms.is_none() {
                first_seen.push(vm.name.clone());
            }
            let in_use = self.vm_in_use(vm, store, &live, &draining, &ephemeral);
            let candidate = Candidate {
                purpose: vm.purpose,
                current: match vm.purpose {
                    VmPurpose::Kit => current_kits.contains(&vm.name),
                    VmPurpose::Shell => current_shells.contains(&vm.name),
                    VmPurpose::Services => true,
                },
                in_use,
                quarantined: vm.quarantined || self.vm_quarantined(store, &vm.name),
                running: vm.running,
                last_used_ms,
            };
            let purpose = match vm.purpose {
                VmPurpose::Kit => "kit",
                VmPurpose::Shell => "shell",
                VmPurpose::Services => "services",
            };
            let (action, reason) = match decide(&candidate, now_ms, idle_ms) {
                Err(reason) => ("kept", reason),
                Ok(reason) if dry_run => ("would_remove", reason),
                Ok(reason) => match self.remove_recorded(vm, store, &live) {
                    Ok(()) => ("removed", reason),
                    Err(Removal::Kept(why)) => ("kept", why),
                    Err(Removal::Failed(error)) => {
                        ("failed", format!("{reason}; not removed: {error}"))
                    }
                },
            };
            entries.push(VmGcEntry {
                vm: vm.name.clone(),
                purpose: purpose.into(),
                action: action.into(),
                reason,
                unix_ms: now_ms,
            });
        }
        for name in foreign {
            entries.push(VmGcEntry {
                vm: name,
                purpose: String::new(),
                action: "not_ours".into(),
                reason: "not recorded by this marsh home; never touched".into(),
                unix_ms: now_ms,
            });
        }
        let ImageGcOutcome {
            images,
            cache_report,
            known_repos,
            known_images,
            present_ids,
        } = self.collect_images(&record, now_ms, dry_run)?;
        if !dry_run {
            let _guard = self
                .vm_gc_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut latest = read(&self.config.control_home);
            latest.last_pass_unix_ms = Some(now_ms);
            for name in first_seen {
                latest.used.entry(name).or_insert(now_ms);
            }
            let names = recorded
                .iter()
                .map(|vm| vm.name.as_str())
                .collect::<BTreeSet<_>>();
            latest.used.retain(|name, _| names.contains(name.as_str()));
            for entry in entries.iter().filter(|entry| entry.action == "removed") {
                latest.used.remove(&entry.vm);
                latest.recent.push(entry.clone());
            }
            let excess = latest.recent.len().saturating_sub(MAX_RECENT);
            latest.recent.drain(..excess);
            for repo in known_repos {
                if latest.known_repos.len() >= MAX_KNOWN_REPOS {
                    break;
                }
                latest.known_repos.insert(repo);
            }
            let removed_ids = images
                .iter()
                .filter(|entry| entry.action == "removed")
                .map(|entry| entry.id.as_str())
                .collect::<BTreeSet<_>>();
            for id in known_images {
                if latest.known_images.len() >= MAX_KNOWN_IMAGES {
                    break;
                }
                latest.known_images.insert(id);
            }
            if let Some(present) = &present_ids {
                latest
                    .known_images
                    .retain(|id| present.contains(id) && !removed_ids.contains(id.as_str()));
            } else {
                latest
                    .known_images
                    .retain(|id| !removed_ids.contains(id.as_str()));
            }
            for entry in images.iter().filter(|entry| entry.action == "removed") {
                latest.recent_images.push(entry.clone());
            }
            let excess = latest.recent_images.len().saturating_sub(MAX_RECENT);
            latest.recent_images.drain(..excess);
            record = latest;
            write(&self.config.control_home, &record)?;
        }
        Ok(VmGcReport {
            dry_run,
            idle_days,
            entries,
            images,
            cache_reclaimed_bytes: cache_report.bytes,
            cache_reclaimed_entries: cache_report.entries,
        })
    }

    fn vm_in_use(
        &self,
        vm: &RecordedVm,
        store: &DaemonStore,
        live: &BTreeSet<String>,
        draining: &BTreeSet<String>,
        ephemeral: &BTreeSet<String>,
    ) -> Option<String> {
        if draining.contains(&vm.name) {
            return Some("finishing a Kit change: removed when its jobs end".into());
        }
        if ephemeral.contains(&vm.name) {
            return Some("an ephemeral-home session's Kit VM".into());
        }
        match vm.purpose {
            VmPurpose::Kit => (store.worker_busy(&vm.name)
                || self.sbx.kit_vm_in_use(&vm.name, live))
            .then(|| "a job or an attached shell uses it".into()),
            VmPurpose::Shell => self
                .sbx
                .shell_vm_in_use(&vm.name)
                .then(|| "an attached shell uses it".into()),
            VmPurpose::Services => None,
        }
    }

    /// Removes one VM `decide` chose. Its conditions are enforced again here,
    /// atomically: the store claim refuses a reserved, quarantined or busy
    /// worker and one with unfinished or uncertain jobs; marsh-sbx refuses it
    /// unless it is listed stopped, under the VM's transition fence.
    fn remove_recorded(
        &self,
        vm: &RecordedVm,
        store: &DaemonStore,
        live: &BTreeSet<String>,
    ) -> Result<(), Removal> {
        // A lifecycle transition (`marsh stop`) is not started under this.
        let _admission = store
            .begin_background_request(format!("the garbage collection of VM {}", vm.name))
            .map_err(|error| Removal::Kept(error.to_string()))?;
        let deadline = Instant::now() + REMOVAL_TIMEOUT;
        if self.vm_quarantined(store, &vm.name) {
            return Err(Removal::Kept("quarantined".into()));
        }
        if vm.purpose == VmPurpose::Shell {
            let mut spec = self.config.shell.clone();
            spec.name.clone_from(&vm.name);
            return self
                .sbx
                .remove_stopped_shell_vm(&spec, deadline)
                .map(|_| ())
                .map_err(|error| Removal::Kept(error.to_string()));
        }
        // The Kit lock of the VM's ownership key, whether or not a command
        // names it: no preparation of the Kit starts on the VM, or chooses
        // its name, while it is removed (`docs/model/KitInstall.tla`).
        let lock = self
            .kit_lock_for_key(&vm.key)
            .map_err(|error| Removal::Failed(error.to_string()))?;
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let registered = store
            .begin_automatic_retire(&vm.name)
            .map_err(|error| Removal::Kept(error.to_string()))?;
        let removed = self
            .sbx
            .remove_unused_kit_vm(&vm.name, &vm.key, live, deadline);
        if registered {
            if removed.is_ok() {
                store
                    .finish_worker_reset(&vm.name, true)
                    .map_err(|error| Removal::Failed(error.to_string()))?;
            } else {
                store.cancel_workers_reset(std::slice::from_ref(&vm.name));
            }
        }
        match removed {
            Ok(_) => {}
            Err(marsh_sbx::SbxError::ActiveWorkerState(_)) => {
                return Err(Removal::Kept("it started or is in use".into()));
            }
            Err(error) => return Err(Removal::Failed(backend_error(error).to_string())),
        }
        self.registered_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&vm.name);
        self.ready_kits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, ready| ready.name != vm.name);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 100 * DAY_MS;

    fn vm(current: bool, last_used_ms: Option<u64>) -> Candidate {
        Candidate {
            purpose: VmPurpose::Kit,
            current,
            in_use: None,
            quarantined: false,
            running: false,
            last_used_ms,
        }
    }

    #[test]
    fn superseded_and_long_unused_vms_go_and_nothing_in_use_does() {
        assert!(
            decide(&vm(false, Some(NOW)), NOW, 3 * DAY_MS)
                .unwrap()
                .starts_with("superseded")
        );
        assert!(
            decide(&vm(true, Some(NOW - 4 * DAY_MS)), NOW, 3 * DAY_MS)
                .unwrap()
                .starts_with("unused for 4 days")
        );
        assert!(decide(&vm(true, Some(NOW - 2 * DAY_MS)), NOW, 3 * DAY_MS).is_err());
        assert!(
            decide(&vm(true, Some(0)), NOW, 0).is_err(),
            "idle retirement off"
        );
        assert_eq!(idle_limit_ms(None, 3), 3 * DAY_MS);
        assert_eq!(idle_limit_ms(Some("30"), 3), 30_000);
        assert!(
            decide(&vm(true, Some(NOW - 60_000)), NOW, 30_000)
                .unwrap()
                .starts_with("unused for 1 minute;")
        );
        assert!(decide(&vm(true, None), NOW, 3 * DAY_MS).is_err());
        let mut used = vm(false, Some(0));
        used.in_use = Some("a job uses it".into());
        assert_eq!(decide(&used, NOW, 3 * DAY_MS), Err("a job uses it".into()));
        let mut quarantined = vm(false, Some(0));
        quarantined.quarantined = true;
        assert!(decide(&quarantined, NOW, 3 * DAY_MS).is_err());
        // A running VM is never removed here, whoever served it.
        let mut running = vm(false, Some(0));
        running.running = true;
        assert!(decide(&running, NOW, 3 * DAY_MS).is_err());
        let mut shell = vm(false, Some(0));
        shell.purpose = VmPurpose::Shell;
        assert!(
            decide(&shell, NOW, 3 * DAY_MS)
                .unwrap()
                .contains("older shell VM")
        );
    }

    #[test]
    fn stock_times_are_read_as_utc() {
        assert_eq!(utc_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            utc_millis("2026-11-03T16:38:03.431+01:00"),
            Some(1_793_720_283_431)
        );
        assert_eq!(
            utc_millis("2026-11-03T15:38:03.431Z"),
            Some(1_793_720_283_431)
        );
        assert_eq!(utc_millis("2000-03-01T00:00:00.5Z"), Some(951_868_800_500));
        for bad in ["2026-11-03T15:38:03", "yesterday", "2026-13-03T00:00:00Z"] {
            assert_eq!(utc_millis(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_idle_limit_comes_from_the_scope_config() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(idle_days(None), 3);
        assert_eq!(idle_days(Some(root.path())), 3);
        fs::write(root.path().join("config.json"), r#"{"vm_idle_days":7}"#).unwrap();
        assert_eq!(idle_days(Some(root.path())), 7);
        fs::write(root.path().join("config.json"), r#"{"vm_idle_days":0}"#).unwrap();
        assert_eq!(idle_days(Some(root.path())), 0);
    }

    #[test]
    fn image_refs_parse_digests_tags_and_ports() {
        let d = format!("sha256:{}", "a".repeat(64));
        assert_eq!(
            parse_image_ref(&format!("docker.io/mcavage/marsh-pi@{d}")),
            (Some("docker.io/mcavage/marsh-pi".into()), Some(d.clone()))
        );
        assert_eq!(
            parse_image_ref(&format!(
                "docker.io/library/marsh-shell-local:sha256-{}@{d}",
                "b".repeat(64)
            )),
            (
                Some("docker.io/library/marsh-shell-local".into()),
                Some(d.clone())
            )
        );
        assert_eq!(
            parse_image_ref(&format!("localhost:5000/team/kit:v1@{d}")),
            (Some("localhost:5000/team/kit".into()), Some(d.clone()))
        );
        assert_eq!(
            parse_image_ref("docker.io/mcavage/marsh-tools:stable"),
            (Some("docker.io/mcavage/marsh-tools".into()), None)
        );
        assert_eq!(parse_image_ref(&d), (None, Some(d)));
        assert_eq!(parse_image_ref("/Users/me/dev/kit"), (None, None));
    }

    fn test_image(
        id: &str,
        names: Vec<String>,
        containers: u64,
        created_at: Option<String>,
    ) -> StockImage {
        StockImage {
            id: id.to_owned(),
            names,
            containers,
            size: 1_500_000_000,
            unique_size: 1_000_000_000,
            created_at,
        }
    }

    #[test]
    fn decide_image_protects_foreign_active_current_tagged_and_fresh_images() {
        let old_d = format!("sha256:{}", "1".repeat(64));
        let cur_d = format!("sha256:{}", "2".repeat(64));
        let foreign_d = format!("sha256:{}", "5".repeat(64));
        let old_time = Some("1970-01-01T00:00:00Z".to_owned());
        let repos = BTreeSet::from([
            "docker.io/mcavage/marsh-pi".to_owned(),
            "docker.io/mcavage/marsh-shell-template".to_owned(),
        ]);
        let known = BTreeSet::new();
        let protected = BTreeMap::from([(cur_d.clone(), "current Kit image".to_owned())]);
        let shell_repo = Some("docker.io/mcavage/marsh-shell-template");
        let check = |img: &StockImage, now: u64| {
            decide_image(
                img,
                &repos,
                &known,
                &protected,
                shell_repo,
                now,
                IMAGE_GRACE_MS,
            )
        };

        let pi = |d: &str| format!("docker.io/mcavage/marsh-pi@{d}");
        assert_eq!(
            check(
                &test_image(
                    &foreign_d,
                    vec![format!("docker.io/sbx/claude@{foreign_d}")],
                    0,
                    old_time.clone()
                ),
                NOW
            ),
            ImageDecision::NotOurs
        );
        assert_eq!(
            check(
                &test_image(&old_d, vec![pi(&old_d)], 1, old_time.clone()),
                NOW
            ),
            ImageDecision::Keep("in use by a VM".into())
        );
        assert_eq!(
            check(
                &test_image(&cur_d, vec![pi(&cur_d)], 0, old_time.clone()),
                NOW
            ),
            ImageDecision::Keep("current Kit image".into())
        );
        assert_eq!(
            check(
                &test_image(
                    &old_d,
                    vec![pi(&old_d), "docker.io/mcavage/marsh-pi:my-backup".into()],
                    0,
                    old_time.clone()
                ),
                NOW
            ),
            ImageDecision::Keep("carries another tag".into())
        );
        assert_eq!(
            check(&test_image(&old_d, vec![pi(&old_d)], 0, None), NOW),
            ImageDecision::Keep("no creation time reported".into())
        );
        assert_eq!(
            check(&test_image(&old_d, vec![pi(&old_d)], 0, old_time), 60_000),
            ImageDecision::Keep("created recently; kept in case a create is in flight".into())
        );
    }

    #[test]
    fn decide_image_removes_superseded_kit_local_and_shell_images_only_for_owning_home() {
        let old_d = format!("sha256:{}", "1".repeat(64));
        let local_d = format!("sha256:{}", "3".repeat(64));
        let shell_old_d = format!("sha256:{}", "4".repeat(64));
        let dev_shell_d = format!("sha256:{}", "5".repeat(64));
        let old_time = Some("1970-01-01T00:00:00Z".to_owned());
        let repos = BTreeSet::from([
            "docker.io/mcavage/marsh-pi".to_owned(),
            "docker.io/mcavage/marsh-shell-template".to_owned(),
        ]);
        let known = BTreeSet::from([local_d.clone()]);
        let protected = BTreeMap::new();
        let shell_repo = Some("docker.io/mcavage/marsh-shell-template");
        let check = |img: &StockImage| {
            decide_image(
                img,
                &repos,
                &known,
                &protected,
                shell_repo,
                NOW,
                IMAGE_GRACE_MS,
            )
        };

        let dev_shell = test_image(
            &dev_shell_d,
            vec![format!(
                "docker.io/library/marsh-shell-local:sha256-{}",
                "9".repeat(64)
            )],
            0,
            old_time.clone(),
        );
        assert_eq!(check(&dev_shell), ImageDecision::NotOurs);
        let mut dev_repos = repos.clone();
        dev_repos.insert(SHELL_LOCAL_REPO.to_owned());
        assert_eq!(
            decide_image(
                &dev_shell,
                &dev_repos,
                &known,
                &protected,
                Some(SHELL_LOCAL_REPO),
                NOW,
                IMAGE_GRACE_MS,
            ),
            ImageDecision::Remove("superseded shell image".into())
        );
        assert_eq!(
            check(&test_image(
                &old_d,
                vec![
                    "docker.io/library/sandbox-kit-assembled:1af616ebfdd0fd5c".into(),
                    format!("docker.io/mcavage/marsh-pi@{old_d}"),
                ],
                0,
                old_time.clone()
            )),
            ImageDecision::Remove("superseded Kit image".into())
        );
        assert_eq!(
            check(&test_image(
                &local_d,
                vec!["docker.io/library/sbx-kit-src:claude-bc4ca6b97054".into()],
                0,
                old_time.clone()
            )),
            ImageDecision::Remove("superseded Kit image".into())
        );
        assert_eq!(
            check(&test_image(
                &shell_old_d,
                vec![format!(
                    "docker.io/mcavage/marsh-shell-template@{shell_old_d}"
                )],
                0,
                old_time
            )),
            ImageDecision::Remove("superseded shell image".into())
        );
        assert_eq!(image_grace_ms(None), IMAGE_GRACE_MS);
        assert_eq!(image_grace_ms(Some("0")), IMAGE_GRACE_MS);
        assert_eq!(image_grace_ms(Some("20")), 20_000);
        assert_eq!(image_grace_ms(Some("99999")), IMAGE_GRACE_MS);
    }
}
