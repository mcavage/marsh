//! Optional native SBX environment additions, outside the guest home.
//! Only MCP and additional workspaces are accepted: marsh owns VM lifecycle,
//! the workload, primary workspace and HOME. `sbxenv.yaml`, `sbxenv.d/*.yaml`
//! and `sbxenvs/COMMAND.yaml` are validated as one snapshot and reloaded live:
//! a valid change replaces the snapshot, an invalid one never does.

use crate::{StockDaemonBackend, backend_error, identity_digest, unix_millis};
use marsh_contracts::MountAccess;
use marsh_daemon::{
    DaemonError, DaemonStore, SbxenvError, SbxenvStatus, ServerAttachment, SessionSpec,
};
use marsh_sbx::{AdmittedHostGrant, KitMixin, McpServer, ReadyKitVm, SbxError};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_MOUNTS: usize = 16;
const MAX_SERVERS: usize = 32;
const MAX_KITS: usize = 16;
const MAX_ENV: usize = 64;
const MAX_DROPINS: usize = 64;
/// A rejected configuration is re-examined at most this often while its files
/// stay unchanged (a missing directory may have been created meanwhile).
const ERROR_RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct Environment {
    pub mounts: Vec<Workspace>,
    pub servers: Vec<McpServer>,
    pub kits: Vec<KitMixin>,
    pub env: BTreeMap<String, String>,
}

/// One validated snapshot of every environment file.
#[derive(Debug, Default, Serialize)]
pub(crate) struct Loaded {
    shared: Environment,
    layers: BTreeMap<String, Environment>,
    /// Resolved executables of local MCP servers, kept out of guests.
    #[serde(skip)]
    extra_roots: Vec<PathBuf>,
    /// The existing files, in load order, and a digest of their bytes.
    #[serde(skip)]
    files: Vec<PathBuf>,
    #[serde(skip)]
    hash: String,
}

impl Loaded {
    fn fingerprint(&self) -> String {
        identity_digest(&serde_json::to_string(self).expect("environment serializes"))
    }

    /// Every distinct server, shared first.
    fn servers(&self) -> Vec<&McpServer> {
        let mut seen = BTreeSet::new();
        std::iter::once(&self.shared)
            .chain(self.layers.values())
            .flat_map(|environment| &environment.servers)
            .filter(|server| seen.insert(server.name.as_str()))
            .collect()
    }
}

/// The files read for one snapshot.
#[derive(Default)]
struct Files {
    paths: Vec<PathBuf>,
    digest: Sha256,
}

impl Files {
    fn add(&mut self, path: &Path, bytes: &[u8]) {
        self.paths.push(path.to_path_buf());
        let name = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str());
        self.digest.update((name.len() as u64).to_le_bytes());
        self.digest.update(name);
        self.digest.update((bytes.len() as u64).to_le_bytes());
        self.digest.update(bytes);
    }
}

/// What a cheap `stat` pass saw: unchanged stamp, unchanged files.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Stamp {
    entries: Vec<(PathBuf, Option<[i128; 7]>)>,
    commands: Vec<String>,
}

#[derive(Debug)]
struct LiveError {
    message: String,
    unix_ms: u64,
    /// Sessions that were already shown this error as a notice.
    notified: BTreeSet<String>,
}

/// The active snapshot and the outcome of the latest check of the files.
#[derive(Debug, Default)]
pub(crate) struct Live {
    loaded: Arc<Loaded>,
    stamp: Stamp,
    last_attempt: Option<Instant>,
    last_reload_ms: Option<u64>,
    error: Option<LiveError>,
    /// Inside-the-project notes already shown, per session and folder.
    inside_noted: BTreeSet<(String, PathBuf)>,
    /// Counts accepted changes to the effective environments.
    generation: u64,
}

/// Which warm VMs the watcher still has to bring up to date.
#[derive(Debug, Default)]
pub(crate) struct Sweep {
    generation: u64,
    pending: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Workspace {
    pub path: PathBuf,
    #[serde(default, rename = "readOnly")]
    pub read_only: bool,
    /// The file and entry that declared this folder, for error messages.
    #[serde(skip)]
    pub origin: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    #[serde(rename = "schemaVersion")]
    schema: String,
    #[serde(default, rename = "additionalWorkspaces")]
    mounts: Vec<Workspace>,
    #[serde(default)]
    mcp: Mcp,
    #[serde(default)]
    kits: Vec<RawKitEntry>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawKitEntry {
    Source(String),
    Mapping(RawKitMapping),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKitMapping {
    source: String,
    #[serde(default)]
    args: BTreeMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mcp {
    #[serde(default)]
    servers: Vec<McpServer>,
}

fn valid_kit_arg_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn anchor_kit_source(source: &str, file: &Path) -> Result<String, DaemonError> {
    if source.is_empty()
        || source.starts_with('-')
        || source
            .bytes()
            .any(|byte| byte == 0 || byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(invalid(
            file,
            "kit source must be a non-empty reference without whitespace or leading '-'",
        ));
    }
    let relative = matches!(source, "." | "..")
        || source.starts_with("./")
        || source.starts_with("../")
        || (Path::new(source)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
            && !source.contains("://")
            && !source.starts_with('/'));
    if source.starts_with('~') || ((relative || source.starts_with('/')) && source.contains('$')) {
        return Err(invalid(
            file,
            "kit paths must be literal paths (no variable or ~ expansion)",
        ));
    }
    if relative {
        let joined = file.parent().expect("environment has parent").join(source);
        let canonical =
            fs::canonicalize(&joined).map_err(|error| invalid(file, &error.to_string()))?;
        return canonical
            .into_os_string()
            .into_string()
            .map_err(|_| invalid(file, "kit path must be valid UTF-8"));
    }
    if source.starts_with('/') {
        let canonical =
            fs::canonicalize(source).map_err(|error| invalid(file, &error.to_string()))?;
        return canonical
            .into_os_string()
            .into_string()
            .map_err(|_| invalid(file, "kit path must be valid UTF-8"));
    }
    Ok(source.to_owned())
}

impl Environment {
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
            && self.servers.is_empty()
            && self.kits.is_empty()
            && self.env.is_empty()
    }

    pub fn fingerprint(&self) -> String {
        identity_digest(&serde_json::to_string(self).expect("environment serializes"))
    }

    fn append_file(&mut self, path: &Path, files: &mut Files) -> Result<(), DaemonError> {
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(invalid(path, &error.to_string())),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Err(invalid(path, "expected a regular file of at most 64 KiB"));
        }
        if metadata.uid() != rustix::process::getuid().as_raw()
            || metadata.permissions().mode() & 0o022 != 0
        {
            return Err(invalid(
                path,
                "environment file must be owned by you and not writable by group or others",
            ));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid(path, "file exceeds 64 KiB"));
        }
        files.add(path, &bytes);
        let document: Document = serde_yaml::from_slice(&bytes).map_err(|error| {
            invalid(
                path,
                &format!(
                    "{error}; supported fields: schemaVersion, mcp.servers, additionalWorkspaces, kits, env"
                ),
            )
        })?;
        if document.schema != "1" {
            return Err(invalid(path, "schemaVersion must be \"1\""));
        }
        for (index, mut mount) in document.mounts.into_iter().enumerate() {
            mount.origin = format!(
                "{}: additionalWorkspaces[{index}] ({})",
                path.display(),
                mount.path.display()
            );
            if mount.path.to_string_lossy().contains('$') || mount.path.starts_with("~") {
                return Err(invalid(
                    path,
                    "mount paths must be literal paths (no variable or ~ expansion)",
                ));
            }
            if mount.path.is_relative() {
                mount.path = path
                    .parent()
                    .expect("environment has parent")
                    .join(mount.path);
            }
            mount.path =
                fs::canonicalize(&mount.path).map_err(|error| invalid(path, &error.to_string()))?;
            if !mount.path.is_dir() {
                return Err(invalid(path, "additional workspace must be a directory"));
            }
            if self
                .mounts
                .iter()
                .any(|previous| overlaps(&previous.path, &mount.path))
            {
                return Err(invalid(
                    path,
                    "additional workspace paths overlap or are duplicated",
                ));
            }
            self.mounts.push(mount);
        }
        self.append_servers(path, document.mcp.servers)?;
        self.append_kits(path, document.kits)?;
        self.append_env(path, document.env)?;
        if self.mounts.len() > MAX_MOUNTS
            || self.servers.len() > MAX_SERVERS
            || self.kits.len() > MAX_KITS
            || self.env.len() > MAX_ENV
        {
            return Err(invalid(
                path,
                "at most 16 additional workspaces, 32 MCP servers, 16 kits, and 64 environment variables per Kit",
            ));
        }
        Ok(())
    }

    fn append_servers(&mut self, path: &Path, servers: Vec<McpServer>) -> Result<(), DaemonError> {
        for server in servers {
            server.validate().map_err(backend_error)?;
            if self
                .servers
                .iter()
                .any(|previous| previous.name == server.name)
            {
                return Err(invalid(
                    path,
                    "duplicate MCP server name across environment layers",
                ));
            }
            self.servers.push(server);
        }
        Ok(())
    }

    fn append_kits(&mut self, path: &Path, entries: Vec<RawKitEntry>) -> Result<(), DaemonError> {
        for entry in entries {
            let (raw_source, args) = match entry {
                RawKitEntry::Source(source) => (source, BTreeMap::new()),
                RawKitEntry::Mapping(mapping) => (mapping.source, mapping.args),
            };
            let source = anchor_kit_source(&raw_source, path)?;
            for (name, value) in &args {
                if !valid_kit_arg_name(name) {
                    return Err(invalid(
                        path,
                        &format!("kit argument {name:?} must match [A-Za-z_][A-Za-z0-9_-]*"),
                    ));
                }
                if value
                    .bytes()
                    .any(|byte| byte == 0 || byte.is_ascii_control())
                {
                    return Err(invalid(
                        path,
                        &format!("kit argument {name:?} value must not contain control characters"),
                    ));
                }
            }
            if let Some(existing) = self.kits.iter_mut().find(|kit| kit.source == source) {
                existing.args.extend(args);
            } else {
                self.kits.push(KitMixin { source, args });
            }
        }
        Ok(())
    }

    fn append_env(
        &mut self,
        path: &Path,
        entries: BTreeMap<String, String>,
    ) -> Result<(), DaemonError> {
        for (name, value) in entries {
            if marsh_contracts::reserved_exported_environment_name(&name)
                || marsh_contracts::placement_bound_environment_name(&name)
            {
                return Err(invalid(
                    path,
                    &format!("environment variable {name:?} is reserved by marsh"),
                ));
            }
            let one = BTreeMap::from([(name.clone(), value.as_bytes().to_vec())]);
            marsh_contracts::validate_exported_environment(&one).map_err(|_| {
                invalid(
                    path,
                    &format!("environment variable {name:?} has an invalid name or value"),
                )
            })?;
            self.env.insert(name, value);
        }
        Ok(())
    }
}

impl Workspace {
    fn origin_or_path(&self) -> String {
        if self.origin.is_empty() {
            "its sbxenv file".into()
        } else {
            self.origin.clone()
        }
    }
}

fn tilde(path: &Path) -> String {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        _ => path.display().to_string(),
    }
}

fn invalid(path: &Path, message: &str) -> DaemonError {
    DaemonError::InvalidState(format!("{}: {message}", path.display()))
}

fn overlaps(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn signature(path: &Path) -> Option<[i128; 7]> {
    let metadata = fs::symlink_metadata(path).ok()?;
    Some([
        metadata.ino().into(),
        metadata.mtime().into(),
        metadata.mtime_nsec().into(),
        metadata.ctime().into(),
        metadata.ctime_nsec().into(),
        metadata.size().into(),
        metadata.mode().into(),
    ])
}

fn require_real_directory(directory: &Path) -> Result<(), DaemonError> {
    if let Ok(metadata) = fs::symlink_metadata(directory)
        && (!metadata.is_dir() || metadata.file_type().is_symlink())
    {
        return Err(invalid(
            directory,
            "expected a real directory, not a symlink",
        ));
    }
    Ok(())
}

/// `sbxenv.d/*.yaml` in name order. Dotfiles and other extensions are not
/// drop-ins, so editor swap files never matter.
fn dropin_files(directory: &Path) -> Result<Vec<PathBuf>, DaemonError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(invalid(directory, &error.to_string())),
    };
    let mut names = entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.strip_suffix(".yaml").is_some() && !name.starts_with('.'))
        .collect::<Vec<_>>();
    names.sort();
    if names.len() > MAX_DROPINS {
        return Err(invalid(directory, "at most 64 drop-in files are supported"));
    }
    Ok(names.into_iter().map(|name| directory.join(name)).collect())
}

fn definition_digest(server: &McpServer) -> String {
    identity_digest(&serde_json::to_string(server).expect("server serializes"))
}

impl StockDaemonBackend {
    fn sbxenv_commands(&self) -> Vec<String> {
        let mut commands = self.command_names();
        if !commands.iter().any(|name| name == "shell") {
            commands.push("shell".into());
        }
        commands
    }

    fn sbxenv_scope(&self) -> PathBuf {
        self.config
            .daemon_home
            .canonicalize()
            .unwrap_or_else(|_| self.config.daemon_home.clone())
    }

    /// Cheap `stat`-only view of every file a load would read.
    fn sbxenv_stamp(&self) -> Stamp {
        let scope = self.sbxenv_scope();
        let directory = scope.join("sbxenvs");
        let dropins = scope.join("sbxenv.d");
        let commands = self.sbxenv_commands();
        let mut paths = vec![
            scope.join("sbxenv.yaml"),
            directory.clone(),
            dropins.clone(),
        ];
        paths.extend(
            commands
                .iter()
                .map(|command| directory.join(format!("{command}.yaml"))),
        );
        paths.extend(dropin_files(&dropins).unwrap_or_default());
        Stamp {
            entries: paths
                .into_iter()
                .map(|path| {
                    let seen = signature(&path);
                    (path, seen)
                })
                .collect(),
            commands,
        }
    }

    /// Read and validate every environment file as one snapshot. No stock
    /// calls, registrations or mounts occur here.
    fn load_sbxenvs(&self) -> Result<Loaded, DaemonError> {
        let scope = self.config.daemon_home.canonicalize()?;
        let directory = scope.join("sbxenvs");
        let dropins = scope.join("sbxenv.d");
        require_real_directory(&directory)?;
        require_real_directory(&dropins)?;
        let mut files = Files::default();
        let mut shared = Environment::default();
        shared.append_file(&scope.join("sbxenv.yaml"), &mut files)?;
        for path in dropin_files(&dropins)? {
            shared.append_file(&path, &mut files)?;
        }
        let mut layers = BTreeMap::new();
        let mut servers = BTreeMap::new();
        let mut workloads = BTreeMap::new();
        for command in self.sbxenv_commands() {
            let mut environment = shared.clone();
            environment.append_file(&directory.join(format!("{command}.yaml")), &mut files)?;
            if let Ok(kit) = self.registered_kit(&command) {
                let fingerprint = environment.fingerprint();
                if workloads
                    .insert(kit.workload.identity().to_owned(), fingerprint.clone())
                    .is_some_and(|previous| previous != fingerprint)
                {
                    return Err(invalid(
                        &directory,
                        "aliases of the same Kit must have identical environments",
                    ));
                }
            }
            for server in &environment.servers {
                if servers
                    .insert(server.name.clone(), server.clone())
                    .is_some_and(|previous| previous != *server)
                {
                    return Err(invalid(
                        &directory,
                        "the same host-global MCP name has different definitions across Kits",
                    ));
                }
            }
            let guest_home = scope.join("home");
            for kit in &environment.kits {
                let candidate = Path::new(&kit.source);
                if candidate.is_absolute() && overlaps(candidate, &guest_home) {
                    return Err(invalid(
                        &scope,
                        "local mixin kit path must be outside the managed HOME",
                    ));
                }
            }
            layers.insert(command, environment);
        }
        let mut extra_roots = Vec::new();
        for server in servers.values().filter(|server| !server.command.is_empty()) {
            let command = Path::new(&server.command);
            let executable = if command.is_absolute() {
                command.to_path_buf()
            } else if command.components().count() == 1 {
                std::env::var_os("PATH")
                    .and_then(|path| {
                        std::env::split_paths(&path)
                            .map(|directory| directory.join(command))
                            .find(|candidate| {
                                candidate.metadata().is_ok_and(|metadata| {
                                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                                })
                            })
                    })
                    .ok_or_else(|| {
                        invalid(&scope, "local MCP command is not installed on the host")
                    })?
            } else {
                return Err(invalid(
                    &scope,
                    "local MCP commands must be absolute paths or installed executable names",
                ));
            };
            extra_roots.push(executable.canonicalize()?);
        }
        Ok(Loaded {
            shared,
            layers,
            extra_roots,
            files: files.paths,
            hash: marsh_contracts::process::hex(&files.digest.finalize()),
        })
    }

    /// Load the optional shared files and each registered command's layer at
    /// daemon start. A start-up error is fatal: there is no earlier good
    /// configuration to keep.
    ///
    /// # Errors
    /// Rejects malformed/unsupported fields, unsafe paths and conflicting server definitions.
    pub fn with_sbxenvs(mut self) -> Result<Self, DaemonError> {
        let stamp = self.sbxenv_stamp();
        let loaded = self.load_sbxenvs()?;
        let scope = self.config.daemon_home.canonicalize()?;
        self.config.protected_guest_roots.extend([
            scope.join("sbxenv.yaml"),
            scope.join("sbxenvs"),
            scope.join("sbxenv.d"),
        ]);
        *self
            .sbxenv
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Live {
            loaded: Arc::new(loaded),
            stamp,
            last_reload_ms: Some(unix_millis(SystemTime::now())),
            ..Live::default()
        };
        Ok(self)
    }

    pub(crate) fn sbxenv_loaded(&self) -> Arc<Loaded> {
        Arc::clone(
            &self
                .sbxenv
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .loaded,
        )
    }

    fn sbxenv_unchanged(live: &Live, stamp: &Stamp) -> bool {
        live.stamp == *stamp
            && (live.error.is_none()
                || live
                    .last_attempt
                    .is_some_and(|attempt| attempt.elapsed() < ERROR_RETRY))
    }

    /// Notice a changed environment file: the cheap check run before every
    /// job or VM preparation and by the watcher. A valid change replaces the
    /// active snapshot, new servers are registered with stock `sbx mcp add`
    /// first. An invalid one is recorded and the last good snapshot stays.
    /// Returns whether the active snapshot changed.
    pub(crate) fn refresh_sbxenv(&self) -> bool {
        let stamp = self.sbxenv_stamp();
        let read = || {
            self.sbxenv
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if Self::sbxenv_unchanged(&read(), &stamp) {
            return false;
        }
        let _serial = self
            .sbxenv_reload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = {
            let live = read();
            if Self::sbxenv_unchanged(&live, &stamp) {
                return false;
            }
            Arc::clone(&live.loaded)
        };
        let result = self.load_sbxenvs().and_then(|next| {
            self.register_new_servers(&previous, &next)?;
            Ok(next)
        });
        let now = unix_millis(SystemTime::now());
        let mut live = self
            .sbxenv
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        live.stamp = stamp;
        live.last_attempt = Some(Instant::now());
        match result {
            Ok(next) => {
                live.error = None;
                let effective = next.fingerprint() != previous.fingerprint();
                let files_changed = next.hash != previous.hash;
                live.loaded = Arc::new(next);
                if effective {
                    live.generation += 1;
                }
                if effective || files_changed {
                    live.last_reload_ms = Some(now);
                }
                effective
            }
            Err(error) => {
                let message = error.to_string().replace(['\n', '\r'], " ");
                if live
                    .error
                    .as_ref()
                    .is_none_or(|current| current.message != message)
                {
                    eprintln!("marshd: sbxenv change ignored: {message}");
                    live.error = Some(LiveError {
                        message,
                        unix_ms: now,
                        notified: BTreeSet::new(),
                    });
                }
                false
            }
        }
    }

    /// Register servers a change added, before the change is accepted, so an
    /// unusable one (for example a name that conflicts with a different
    /// host-global definition) is rejected as a whole.
    fn register_new_servers(&self, previous: &Loaded, next: &Loaded) -> Result<(), DaemonError> {
        let known = previous.servers();
        for server in next.servers() {
            if known.contains(&server) {
                continue;
            }
            self.sbx.ensure_mcp_server(server).map_err(|error| {
                invalid(
                    &self.sbxenv_scope(),
                    &format!("MCP server {}: {}", server.name, backend_error(error)),
                )
            })?;
        }
        Ok(())
    }

    /// One line, once per session, while the files on disk are rejected.
    pub(crate) fn send_sbxenv_notice(&self, session_id: &str, attachment: &ServerAttachment) {
        let message = {
            let mut live = self
                .sbxenv
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(error) = live.error.as_mut() else {
                return;
            };
            if error.notified.len() >= 256 || !error.notified.insert(session_id.to_owned()) {
                return;
            }
            format!(
                "marsh: sbxenv change ignored, still using the last good configuration: {}",
                error.message
            )
        };
        let _ = attachment.send(&marsh_daemon::AttachmentFrame::Notice { message });
    }

    pub(crate) fn sbxenv_status_document(&self) -> SbxenvStatus {
        let live = self
            .sbxenv
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        SbxenvStatus {
            files: live.loaded.files.clone(),
            hash: live.loaded.hash.clone(),
            last_reload_unix_ms: live.last_reload_ms,
            last_error: live.error.as_ref().map(|error| SbxenvError {
                message: error.message.clone(),
                unix_ms: error.unix_ms,
            }),
        }
    }

    /// The watcher's pass: notice file changes, then bring each warm Kit VM
    /// up to date (new servers loaded; removed ones unloaded once the VM has
    /// no running job), so a running agent sees them without a new job.
    pub(crate) fn watch_sbxenv_pass(&self, store: &DaemonStore) {
        self.refresh_sbxenv();
        let generation = self
            .sbxenv
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation;
        {
            let mut sweep = self
                .sbxenv_sweep
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if sweep.generation == generation && !sweep.pending {
                return;
            }
            sweep.generation = generation;
            sweep.pending = false;
        }
        let vms = self
            .ready_kits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(key, vm)| (key.clone(), vm.clone()))
            .collect::<Vec<_>>();
        let mut pending = false;
        for (key, vm) in vms {
            // Recovery owns quarantined VMs; a reload must not configure them.
            if self.vm_quarantined(store, &vm.name) {
                continue;
            }
            let desired_mixins = self.effective_mixins_for_workload_identity(&vm.kit_ref);
            if vm.mixins != desired_mixins {
                let Ok(lock) = self.kit_lock_for_key(&vm.kit_ref) else {
                    pending = true;
                    continue;
                };
                let _guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if store.worker_busy(&vm.name) {
                    if store.has_running_job_on(&vm.name)
                        && !self.vm_quarantined(store, &vm.name)
                        && store.jobs_whose_execution_may_run(&vm.name).is_empty()
                        && self
                            .sbx
                            .recorded_vm_name(marsh_sbx::VmPurpose::Kit, &vm.kit_ref)
                            .as_deref()
                            == Some(vm.name.as_str())
                    {
                        let command = self
                            .kit_names_for_workload(&vm.kit_ref)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| vm.name.clone());
                        if let Err(error) = self.drain_active_kit_vm(
                            &command,
                            &vm.name,
                            &vm.kit_ref,
                            "sbxenv-update",
                        ) {
                            eprintln!("marshd: sbxenv: {}: {error}", vm.name);
                            pending = true;
                        }
                    } else {
                        pending = true;
                    }
                } else {
                    self.ready_kits
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&key);
                }
                continue;
            }
            match self.configure_prepared_mcp(&vm, false, store) {
                Ok(deferred) => pending |= deferred,
                Err(error) => eprintln!("marshd: sbxenv: {}: {error}", vm.name),
            }
        }
        if pending {
            self.sbxenv_sweep
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = true;
        }
    }

    pub(crate) fn environment(&self, command: &str) -> Environment {
        let loaded = self.sbxenv_loaded();
        loaded.layers.get(command).unwrap_or(&loaded.shared).clone()
    }

    pub(crate) fn environment_for_workload(&self, workload_identity: &str) -> Environment {
        let loaded = self.sbxenv_loaded();
        loaded
            .layers
            .iter()
            .find_map(|(name, environment)| {
                self.registered_kit(name)
                    .ok()
                    .filter(|kit| {
                        workload_identity == kit.workload.identity()
                            || workload_identity
                                .strip_prefix(kit.workload.identity())
                                .is_some_and(|rest| rest.starts_with('@'))
                    })
                    .map(|_| environment.clone())
            })
            .unwrap_or_else(|| loaded.shared.clone())
    }

    pub(crate) fn dynamic_protected_roots(&self) -> Vec<PathBuf> {
        self.sbxenv_loaded().extra_roots.clone()
    }

    pub(crate) fn protected_roots(&self) -> Vec<PathBuf> {
        let mut roots = self.config.protected_guest_roots.clone();
        roots.extend(self.dynamic_protected_roots());
        roots
    }

    /// The environment as this session sees it: an extra folder inside the
    /// project is already visible at its own path and is dropped (and
    /// returned); one that contains the project or touches the managed HOME
    /// is refused, naming the file and entry to change.
    pub(crate) fn session_environment(
        session: &SessionSpec,
        environment: &Environment,
    ) -> Result<Environment, DaemonError> {
        Ok(Self::fit_environment(session, environment)?.0)
    }

    fn fit_environment(
        session: &SessionSpec,
        environment: &Environment,
    ) -> Result<(Environment, Vec<(PathBuf, bool)>), DaemonError> {
        let mut inside = Vec::new();
        if session.ephemeral_home {
            return Ok((Environment::default(), inside));
        }
        let mut fitted = Environment {
            mounts: Vec::new(),
            servers: environment.servers.clone(),
            kits: environment.kits.clone(),
            env: environment.env.clone(),
        };
        let project = session.launch_directory.canonicalize()?;
        let home = session.home_backing.canonicalize()?;
        for mount in &environment.mounts {
            let conflict = |what: &str| {
                DaemonError::InvalidState(format!(
                    "extra folder {} {what}; change or remove that entry in {}",
                    mount.path.display(),
                    mount.origin_or_path()
                ))
            };
            if overlaps(&mount.path, &home) || session.guest_home.starts_with(&mount.path) {
                return Err(conflict("overlaps the managed HOME"));
            }
            if project.starts_with(&mount.path) && mount.path != project {
                return Err(conflict(&format!(
                    "contains the project {}",
                    project.display()
                )));
            }
            if mount.path == project && mount.read_only {
                return Err(conflict(
                    "is the project itself with readOnly: true; marsh can't mount the project read-only",
                ));
            }
            if mount.path.starts_with(&project) {
                inside.push((mount.path.clone(), mount.read_only));
                continue;
            }
            fitted.mounts.push(mount.clone());
        }
        Ok((fitted, inside))
    }

    /// One stderr line per session and folder for each extra folder that is
    /// skipped because the project already contains it. A shell's client
    /// accepts only notices until the shell is ready, so `shell` sends the
    /// line as one.
    pub(crate) fn send_inside_project_notes(
        &self,
        session: &SessionSpec,
        environment: &Environment,
        attachment: &ServerAttachment,
        shell: bool,
    ) {
        let Ok((_, inside)) = Self::fit_environment(session, environment) else {
            return;
        };
        for (path, read_only) in inside {
            let fresh = {
                let mut live = self
                    .sbxenv
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                live.inside_noted.len() < 1024
                    && live
                        .inside_noted
                        .insert((session.session_id.clone(), path.clone()))
            };
            if fresh {
                let line = if read_only {
                    format!(
                        "marsh: {} is inside the project; jobs see it read-only",
                        tilde(&path)
                    )
                } else {
                    format!(
                        "marsh: {} is inside the project; already visible",
                        tilde(&path)
                    )
                };
                let _ = attachment.send(&if shell {
                    marsh_daemon::AttachmentFrame::Notice { message: line }
                } else {
                    marsh_daemon::AttachmentFrame::Stderr {
                        bytes: format!("{line}\n").into_bytes(),
                    }
                });
            }
        }
    }

    /// Extra folders marked `readOnly` inside the project: each Kit job
    /// binds them read-only over its project mount (a shell VM does not).
    ///
    /// # Errors
    /// As [`Self::session_environment`].
    pub(crate) fn read_only_inside(
        session: &SessionSpec,
        environment: &Environment,
    ) -> Result<Vec<PathBuf>, DaemonError> {
        Ok(Self::fit_environment(session, environment)?
            .1
            .into_iter()
            .filter_map(|(path, read_only)| read_only.then_some(path))
            .collect())
    }

    pub(crate) fn additional_grants(
        &self,
        session: &SessionSpec,
        environment: &Environment,
    ) -> Result<Vec<AdmittedHostGrant>, DaemonError> {
        if session.ephemeral_home {
            return Ok(Vec::new());
        }
        let (environment, _) = Self::fit_environment(session, environment)?;
        let sources = environment
            .mounts
            .iter()
            .map(|mount| mount.path.as_path())
            .collect::<Vec<_>>();
        marsh_daemon::reject_guest_mount_overlap(&sources, &self.protected_roots())
            .map_err(DaemonError::InvalidState)?;
        let grants = environment
            .mounts
            .iter()
            .map(|mount| {
                AdmittedHostGrant::open(
                    mount.path.clone(),
                    mount.path.clone(),
                    if mount.read_only {
                        MountAccess::ReadOnly
                    } else {
                        MountAccess::ReadWrite
                    },
                )
                .map_err(backend_error)
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.sbx
            .preflight_host_grants_evicting_idle(&grants)
            .map_err(backend_error)?;
        Ok(grants)
    }

    pub(crate) fn inherited_environment(
        &self,
        mounts: &[marsh_daemon::PublicMount],
    ) -> Environment {
        // The parent's journal, never the child's Kit configuration, determines
        // which already-authorized additional sources are inherited.
        let loaded = self.sbxenv_loaded();
        let mut environment = Environment::default();
        for mount in mounts {
            if let Some(source) = loaded
                .layers
                .values()
                .flat_map(|env| &env.mounts)
                .find(|source| source.path == mount.target)
            {
                let mut source = source.clone();
                source.read_only = mount.access != "read_write";
                environment.mounts.push(source);
            }
        }
        environment
    }

    /// Bring one VM's loaded servers in line with `servers`: load the missing
    /// ones, and unload the ones no longer declared (or declared differently)
    /// unless `busy`; a busy VM keeps them until a later pass finds it idle.
    /// Returns whether an unload was deferred. A failed unload is logged, not
    /// fatal: the server is gone from the files and from every new VM.
    fn sync_mcp(
        &self,
        vm: &str,
        cold_started: bool,
        servers: &[McpServer],
        busy: bool,
        load: &dyn Fn(&McpServer) -> Result<(), SbxError>,
        unload: &dyn Fn(&str) -> Result<(), SbxError>,
    ) -> Result<bool, DaemonError> {
        let mut vms = self
            .configured_mcp_vms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cold_started {
            vms.remove(vm);
        }
        let loaded = vms.entry(vm.to_owned()).or_default();
        let wanted = servers
            .iter()
            .map(|server| (server.name.as_str(), definition_digest(server)))
            .collect::<BTreeMap<_, _>>();
        let stale = loaded
            .iter()
            .filter(|(name, digest)| wanted.get(name.as_str()) != Some(*digest))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let deferred = busy && !stale.is_empty();
        if !busy {
            for name in &stale {
                if let Err(error) = unload(name) {
                    eprintln!("marshd: sbxenv: could not unload {name} from {vm}: {error}");
                }
                loaded.remove(name);
            }
        }
        for server in servers {
            // A changed definition waits behind its old copy on a busy VM.
            if loaded.contains_key(&server.name) {
                continue;
            }
            load(server).map_err(backend_error)?;
            loaded.insert(server.name.clone(), wanted[server.name.as_str()].clone());
        }
        Ok(deferred)
    }

    pub(crate) fn configure_kit_mcp(
        &self,
        vm: &ReadyKitVm,
        fresh: bool,
        environment: &Environment,
        busy: bool,
    ) -> Result<bool, DaemonError> {
        self.sync_mcp(
            &vm.name,
            fresh,
            &environment.servers,
            busy,
            &|server| {
                self.sbx.ensure_mcp_server(server)?;
                self.sbx.load_mcp_server(vm, &server.name)
            },
            &|name| self.sbx.unload_mcp_server(vm, name),
        )
    }

    /// Apply the active environment of the command whose Kit `vm` is, to `vm`.
    /// `fresh`: the VM was created by this very preparation, so nothing the
    /// daemon remembers about its name applies (a cached `ReadyKitVm` still
    /// says `cold_started`, but is not fresh).
    pub(crate) fn configure_prepared_mcp(
        &self,
        vm: &ReadyKitVm,
        fresh: bool,
        store: &DaemonStore,
    ) -> Result<bool, DaemonError> {
        // Compare the captured workload against its registered authority; do not
        // re-fingerprint live source files while finishing a preparation.
        let environment = self.environment_for_workload(&vm.kit_ref);
        self.configure_kit_mcp(vm, fresh, &environment, store.worker_busy(&vm.name))
    }

    /// `others_attached`: another shell is attached, so nothing is unloaded.
    pub(crate) fn configure_shell_mcp(
        &self,
        vm: &marsh_sbx::ReadyShellVm,
        environment: &Environment,
        others_attached: bool,
    ) -> Result<(), DaemonError> {
        self.sync_mcp(
            &vm.name,
            vm.cold_started,
            &environment.servers,
            others_attached,
            &|server| {
                self.sbx.ensure_mcp_server(server)?;
                self.sbx.load_shell_mcp_server(vm, &server.name)
            },
            &|name| self.sbx.unload_shell_mcp_server(vm, name),
        )
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RegisteredKit, tests::backend_for_kit_identity};
    use marsh_sbx::NativeKitRef;

    fn backend(root: &Path) -> StockDaemonBackend {
        backend_for_kit_identity(
            root,
            BTreeMap::from([
                (
                    "pi".into(),
                    RegisteredKit {
                        workload: NativeKitRef::immutable_oci(format!(
                            "example/pi@sha256:{}",
                            "a".repeat(64)
                        ))
                        .unwrap(),
                    },
                ),
                (
                    "codex".into(),
                    RegisteredKit {
                        workload: NativeKitRef::immutable_oci(format!(
                            "example/codex@sha256:{}",
                            "b".repeat(64)
                        ))
                        .unwrap(),
                    },
                ),
            ]),
        )
    }

    #[test]
    fn native_layers_are_additive_per_kit_and_reload_live() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        fs::create_dir(scope.join("sbxenvs")).unwrap();
        fs::create_dir(scope.join("reference")).unwrap();
        fs::create_dir(scope.join("notes")).unwrap();
        fs::write(
            scope.join("sbxenv.yaml"),
            "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: reference\n    readOnly: true\n",
        )
        .unwrap();
        fs::write(scope.join("sbxenvs/pi.yaml"), "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: ../notes\nmcp:\n  servers:\n    - name: granola\n      url: https://mcp.granola.ai/mcp\n").unwrap();
        let configured = backend(&scope).with_sbxenvs().unwrap();
        let pi = configured.environment("pi");
        assert_eq!(pi.mounts.len(), 2);
        assert_eq!(pi.mounts[0].path, scope.join("reference"));
        assert!(pi.mounts[0].read_only);
        assert_eq!(pi.mounts[1].path, scope.join("notes"));
        assert!(!pi.mounts[1].read_only);
        assert_eq!(pi.servers[0].name, "granola");
        assert_eq!(configured.environment("codex").mounts.len(), 1);
        assert_eq!(configured.environment("codex").servers, Vec::new());
        // The VM does not depend on the files; a live change keeps it.
        let before = configured.kit_spec("pi").unwrap().name;
        fs::write(scope.join("sbxenvs/pi.yaml"), "schemaVersion: '1'\n").unwrap();
        assert!(configured.refresh_sbxenv());
        assert_eq!(configured.kit_spec("pi").unwrap().name, before);
        assert_eq!(configured.environment("pi").servers, Vec::new());
        assert_eq!(configured.environment("pi").mounts.len(), 1);
        assert!(!configured.refresh_sbxenv());
    }

    fn session(project: &Path, home: &Path) -> SessionSpec {
        SessionSpec {
            session_id: "s".into(),
            username: "u".into(),
            uid: 1000,
            gid: 1000,
            launch_directory: project.to_path_buf(),
            guest_home: PathBuf::from("/home/u"),
            home_backing: home.to_path_buf(),
            ephemeral_home: false,
            terminal: true,
            terminal_size: None,
        }
    }

    /// A `readOnly` folder inside the project becomes a job guard; the
    /// project itself read-only is refused.
    #[test]
    fn read_only_folders_inside_the_project_become_job_guards() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        let project = scope.join("dev");
        let inside = project.join("pack");
        let home = scope.join("home");
        for dir in [&inside, &home, &scope.join("sbxenvs")] {
            fs::create_dir_all(dir).unwrap();
        }
        // `readOnly` inside the project is kept, for a read-only overlay.
        fs::write(
            scope.join("sbxenvs/pi.yaml"),
            format!(
                "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: {}\n    readOnly: true\n",
                inside.display()
            ),
        )
        .unwrap();
        let configured = backend(&scope).with_sbxenvs().unwrap();
        assert_eq!(
            StockDaemonBackend::read_only_inside(
                &session(&project, &home),
                &configured.environment("pi")
            )
            .unwrap(),
            std::slice::from_ref(&inside)
        );
        // What a top-level job's view binds over the project: the guards
        // and that folder.
        let Ok(view) = StockDaemonBackend::job_view(
            &session(&project, &home),
            &configured.environment("pi"),
            None,
            None,
        ) else {
            panic!("view refused");
        };
        assert!(
            view.mounts
                .iter()
                .any(|mount| mount.target == inside && mount.access == "read_only")
        );
        let guards = view.guards;
        assert!(guards.contains(&(inside.clone(), false)));
        assert!(guards.contains(&(project.join(".marsh"), false)));
        let guards_of = |confined, child| {
            StockDaemonBackend::job_guards(
                &session(&project, &home),
                &configured.environment("pi"),
                confined,
                child,
            )
            .unwrap()
        };
        assert_eq!(guards_of(true, false), [], "a fork job binds its own");
        assert!(!guards_of(false, true).contains(&(inside.clone(), false)));

        // The project itself, read-only: refused, naming the entry.
        fs::write(
            scope.join("sbxenvs/pi.yaml"),
            format!(
                "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: {}\n    readOnly: true\n",
                project.display()
            ),
        )
        .unwrap();
        let configured = backend(&scope).with_sbxenvs().unwrap();
        let message = StockDaemonBackend::job_guards(
            &session(&project, &home),
            &configured.environment("pi"),
            false,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(message.contains("is the project itself"), "{message}");
    }

    #[test]
    fn extra_folder_inside_the_project_is_skipped_and_real_conflicts_name_the_entry() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        let wrap = scope.join("wrap");
        let project = wrap.join("dev");
        let inside = project.join("pack");
        let outside = scope.join("outside");
        let home = scope.join("home");
        for dir in [&inside, &outside, &home, &scope.join("sbxenvs")] {
            fs::create_dir_all(dir).unwrap();
        }
        let write = |paths: &[&Path]| {
            use std::fmt::Write as _;
            let mut entries = String::new();
            for path in paths {
                writeln!(entries, "  - path: {}", path.display()).unwrap();
            }
            fs::write(
                scope.join("sbxenvs/pi.yaml"),
                format!("schemaVersion: '1'\nadditionalWorkspaces:\n{entries}"),
            )
            .unwrap();
        };
        let fit = |project: &Path, home: &Path| {
            let configured = backend(&scope).with_sbxenvs().unwrap();
            StockDaemonBackend::fit_environment(
                &session(project, home),
                &configured.environment("pi"),
            )
        };

        write(&[&inside, &outside]);
        let (environment, skipped) = fit(&project, &home).unwrap();
        assert_eq!(skipped, [(inside.clone(), false)]);
        assert_eq!(environment.mounts.len(), 1);
        assert_eq!(environment.mounts[0].path, outside);

        // The project inside an extra folder: refused, naming file and entry.
        write(&[&outside, &wrap]);
        let message = fit(&project, &home).unwrap_err().to_string();
        assert!(message.contains("contains the project"), "{message}");
        assert!(
            message.contains("sbxenvs/pi.yaml: additionalWorkspaces[1]"),
            "{message}"
        );

        // Any overlap with the managed HOME: refused likewise.
        write(&[&home]);
        let message = fit(&project, &home).unwrap_err().to_string();
        assert!(message.contains("managed HOME"), "{message}");
        assert!(
            message.contains("sbxenvs/pi.yaml: additionalWorkspaces[0]"),
            "{message}"
        );
    }

    #[test]
    fn dropins_concatenate_in_name_order_and_reload_live() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        fs::create_dir_all(scope.join("sbxenv.d")).unwrap();
        for name in ["one", "two", "three"] {
            fs::create_dir(scope.join(name)).unwrap();
        }
        let mount = |name: &str| {
            format!("schemaVersion: '1'\nadditionalWorkspaces:\n  - path: ../{name}\n")
        };
        fs::write(scope.join("sbxenv.d/20-b.yaml"), mount("two")).unwrap();
        fs::write(scope.join("sbxenv.d/10-a.yaml"), mount("one")).unwrap();
        fs::write(scope.join("sbxenv.d/.hidden.yaml"), "not yaml: [").unwrap();
        fs::write(scope.join("sbxenv.d/notes.txt"), "ignored").unwrap();
        let configured = backend(&scope).with_sbxenvs().unwrap();
        let paths = |backend: &StockDaemonBackend| {
            backend
                .environment("pi")
                .mounts
                .into_iter()
                .map(|mount| mount.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(paths(&configured), [scope.join("one"), scope.join("two")]);
        let status = configured.sbxenv_status_document();
        assert_eq!(status.files.len(), 2);
        assert!(status.last_error.is_none());
        let hash = status.hash;
        fs::write(scope.join("sbxenv.d/15-c.yaml"), mount("three")).unwrap();
        assert!(configured.refresh_sbxenv());
        assert_eq!(
            paths(&configured),
            [scope.join("one"), scope.join("three"), scope.join("two")]
        );
        assert_ne!(configured.sbxenv_status_document().hash, hash);
    }

    #[test]
    fn invalid_change_keeps_last_good_and_reports_error() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        fs::create_dir(scope.join("sbxenv.d")).unwrap();
        fs::create_dir(scope.join("reference")).unwrap();
        let file = scope.join("sbxenv.yaml");
        let good = format!(
            "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: {}\n",
            scope.join("reference").display()
        );
        let good = good.as_str();
        fs::write(&file, good).unwrap();
        let configured = backend(&scope).with_sbxenvs().unwrap();
        let hash = configured.sbxenv_status_document().hash;
        for broken in [
            "schemaVersion: '1'\nbogus: true\n",
            "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: missing\n",
        ] {
            fs::write(&file, broken).unwrap();
            assert!(!configured.refresh_sbxenv());
            let status = configured.sbxenv_status_document();
            assert!(status.last_error.is_some(), "{broken}");
            assert_eq!(status.hash, hash);
            assert_eq!(configured.environment("pi").mounts.len(), 1);
        }
        // A drop-in that duplicates the shared directory is also rejected.
        fs::write(&file, good).unwrap();
        fs::write(scope.join("sbxenv.d/dup.yaml"), good).unwrap();
        assert!(!configured.refresh_sbxenv());
        assert!(
            configured
                .sbxenv_status_document()
                .last_error
                .unwrap()
                .message
                .contains("overlap")
        );
        fs::remove_file(scope.join("sbxenv.d/dup.yaml")).unwrap();
        configured.refresh_sbxenv();
        assert!(configured.sbxenv_status_document().last_error.is_none());
        assert_eq!(configured.sbxenv_status_document().hash, hash);
    }

    #[test]
    fn unsupported_fields_duplicate_layers_and_symlinks_fail_before_stock_calls() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        let file = scope.join("sbxenv.yaml");
        for document in [
            "schemaVersion: '9'\n",
            "schemaVersion: '1'\nagent: pi\n",
            "schemaVersion: '1'\nsecrets: {}\n",
            "schemaVersion: '1'\nlifecycle: {}\n",
            "schemaVersion: '1'\nmcp:\n  servers:\n    - name: x\n      url: https://example.com/mcp\n      command: /usr/bin/printf\n",
            "schemaVersion: '1'\nadditionalWorkspaces:\n  - path: missing\n",
            "schemaVersion: '1'\nschemaVersion: '1'\n",
        ] {
            fs::write(&file, document).unwrap();
            assert!(backend(&scope).with_sbxenvs().is_err(), "{document}");
            assert_eq!(fs::read_to_string(&file).unwrap(), document);
        }
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(scope.join("missing"), &file).unwrap();
        assert!(backend(&scope).with_sbxenvs().is_err());
        fs::remove_file(&file).unwrap();
        fs::create_dir(scope.join("sbxenvs")).unwrap();
        let duplicate = "schemaVersion: '1'\nmcp:\n  servers:\n    - name: x\n      url: https://example.com/mcp\n";
        fs::write(&file, duplicate).unwrap();
        fs::write(scope.join("sbxenvs/pi.yaml"), duplicate).unwrap();
        assert!(backend(&scope).with_sbxenvs().is_err());
    }

    #[test]
    fn aliases_cannot_give_one_workload_two_vm_authorities() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        fs::create_dir(scope.join("sbxenvs")).unwrap();
        fs::write(scope.join("sbxenvs/alias.yaml"), "schemaVersion: '1'\nmcp:\n  servers:\n    - name: x\n      url: https://example.com/mcp\n").unwrap();
        let mut configured = backend(&scope);
        configured
            .commands
            .insert("alias".into(), configured.commands["pi"].clone());
        assert!(
            configured
                .with_sbxenvs()
                .err()
                .unwrap()
                .to_string()
                .contains("aliases")
        );
    }

    #[test]
    fn kits_and_env_layer_coalesce_anchor_and_validate() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        let mixin_dir = scope.join("local-mixin");
        fs::create_dir_all(&mixin_dir).unwrap();
        fs::create_dir_all(scope.join("sbxenv.d")).unwrap();
        fs::create_dir_all(scope.join("sbxenvs")).unwrap();

        fs::write(
            scope.join("sbxenv.yaml"),
            "schemaVersion: '1'\nkits:\n  - docker.io/example/base-mixin:1\n  - ./local-mixin\nenv:\n  SHARED_VAR: from-base\n  OVERRIDE_ME: base\n",
        )
        .unwrap();
        fs::write(
            scope.join("sbxenv.d/10-extra.yaml"),
            "schemaVersion: '1'\nkits:\n  - source: docker.io/example/base-mixin:1\n    args:\n      region: us-east-1\nenv:\n  OVERRIDE_ME: dropin\n",
        )
        .unwrap();
        fs::write(
            scope.join("sbxenvs/pi.yaml"),
            "schemaVersion: '1'\nkits:\n  - source: docker.io/example/base-mixin:1\n    args:\n      region: eu-west-1\n      tier: gold\n  - docker.io/example/pi-only:latest\nenv:\n  OVERRIDE_ME: pi\n  PI_ONLY: '1'\n",
        )
        .unwrap();

        let configured = backend(&scope).with_sbxenvs().unwrap();
        let pi = configured.environment("pi");
        assert_eq!(
            pi.kits,
            vec![
                KitMixin {
                    source: "docker.io/example/base-mixin:1".into(),
                    args: BTreeMap::from([
                        ("region".into(), "eu-west-1".into()),
                        ("tier".into(), "gold".into()),
                    ]),
                },
                KitMixin {
                    source: mixin_dir.display().to_string(),
                    args: BTreeMap::new(),
                },
                KitMixin {
                    source: "docker.io/example/pi-only:latest".into(),
                    args: BTreeMap::new(),
                },
            ]
        );
        assert_eq!(
            pi.env,
            BTreeMap::from([
                ("OVERRIDE_ME".into(), "pi".into()),
                ("PI_ONLY".into(), "1".into()),
                ("SHARED_VAR".into(), "from-base".into()),
            ])
        );

        let codex = configured.environment("codex");
        assert_eq!(codex.kits.len(), 2);
        assert_eq!(
            codex.kits[0].args.get("region").map(String::as_str),
            Some("us-east-1")
        );
        assert_eq!(
            codex.env.get("OVERRIDE_ME").map(String::as_str),
            Some("dropin")
        );
        assert!(!codex.env.contains_key("PI_ONLY"));

        // `kit_spec` carries the workload's mixins and `job_environment_rules` merges `env`
        // under daemon `config.env.set` (and skips it for ephemeral homes).
        let spec = configured.kit_spec("pi").unwrap();
        assert_eq!(spec.mixins, pi.kits);
        let rules = configured.job_environment_rules("pi", false);
        assert_eq!(
            rules.set.get("OVERRIDE_ME").map(Vec::as_slice),
            Some(b"pi".as_slice())
        );
        let ephemeral_rules = configured.job_environment_rules("pi", true);
        assert!(!ephemeral_rules.set.contains_key("OVERRIDE_ME"));
    }

    #[test]
    fn invalid_kits_and_reserved_env_vars_are_refused() {
        let root = tempfile::tempdir().unwrap();
        let scope = root.path().canonicalize().unwrap();
        let guest_mixin = scope.join("home/evil-mixin");
        fs::create_dir_all(&guest_mixin).unwrap();
        let file = scope.join("sbxenv.yaml");

        for document in [
            "schemaVersion: '1'\nkits:\n  - --bad-flag\n".to_owned(),
            "schemaVersion: '1'\nkits:\n  - ''\n".to_owned(),
            "schemaVersion: '1'\nkits:\n  - 'has space'\n".to_owned(),
            "schemaVersion: '1'\nkits:\n  - ~/home-mixin\n".to_owned(),
            "schemaVersion: '1'\nkits:\n  - source: docker.io/a/b:1\n    arg: oops\n".to_owned(),
            "schemaVersion: '1'\nkits:\n  - source: docker.io/a/b:1\n    args:\n      bad.name: x\n".to_owned(),
            format!("schemaVersion: '1'\nkits:\n  - {}\n", guest_mixin.display()),
            "schemaVersion: '1'\nenv:\n  MARSH_HOME: /tmp/x\n".to_owned(),
            "schemaVersion: '1'\nenv:\n  HTTP_PROXY: http://evil\n".to_owned(),
            "schemaVersion: '1'\nenv:\n  HOME: /tmp/x\n".to_owned(),
        ] {
            fs::write(&file, &document).unwrap();
            assert!(backend(&scope).with_sbxenvs().is_err(), "{document}");
        }
    }
}
