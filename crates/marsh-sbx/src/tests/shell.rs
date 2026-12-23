//! Shell VMs: initialization, the retained supervisor, attach, relays, mounts
//! and recovery.
use super::stock_model::verb;
use super::*;

const SHELL: &str = "marsh-shell-cache";

fn ready_shell(model: &Arc<StockModel>) -> (StockSbx, ShellFixture, ReadyShellVm) {
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    (adapter, shell, vm)
}

/// The flat stock target the adapter mounts `grant` at.
fn flat(grant: &AdmittedHostGrant) -> PathBuf {
    shell_grant_path(&grant.source, &grant.identity, &grant.target, grant.access)
}

/// The mount-related calls in order: stock `mount`/`umount` as `verb FLAT`,
/// the supervisor's binds as `bind|unbind NATURAL`.
fn mount_log(model: &StockModel) -> Vec<String> {
    model
        .calls()
        .iter()
        .filter_map(|call| match call.verb() {
            "mount" | "umount" => {
                let target = call.args[2].split(':').nth(1).unwrap_or_default();
                Some(format!("{} {target}", call.verb()))
            }
            "bind" | "unbind" if call.program == Path::new("supervisor") => {
                Some(format!("{} {}", call.verb(), call.args[3]))
            }
            _ => None,
        })
        .collect()
}

/// A shell VM with a live supervisor, and the project and selected home as
/// admitted grants (`/Users/alice` is the home).
fn shell_with_grants(
    model: &Arc<StockModel>,
) -> (StockSbx, ShellFixture, ReadyShellVm, Vec<AdmittedHostGrant>) {
    let (adapter, shell, vm) = ready_shell(model);
    let grants = shell_grants(&shell.project(), &shell.selected_home());
    (adapter, shell, vm, grants)
}

#[test]
fn cold_shell_installs_the_shell_and_creates_the_host_identical_user() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    assert!(vm.cold_started);
    let guest = model.vm(SHELL).unwrap();
    assert_eq!(adapter.ownership.uuid(SHELL), Some(guest.id.clone()));
    assert_eq!(guest.files["/usr/local/bin/marsh"], b"marsh shell");
    assert_eq!(guest.users["alice"], (501, 20));
    let marker =
        serde_json::from_slice::<OwnedWorkerMarker>(&guest.files["/var/lib/marsh/worker.json"])
            .unwrap();
    assert_eq!(
        marker.profile,
        shell_marker(SHELL, shell.spec.image.as_str())
    );
    assert!(!guest.files.contains_key(RELAY_PATH));
    assert_eq!(model.retained_spawns("/usr/local/bin/marsh"), 1);
}

#[test]
fn cold_shell_rejects_a_guest_user_with_another_numeric_identity() {
    let model = StockModel::new();
    model.add_template_user("alice", 777, 20);
    let shell = ShellFixture::new();
    assert!(matches!(
        model.adapter().ensure_shell_vm(&shell.spec),
        Err(SbxError::InvalidShellUser)
    ));
    assert_eq!(model.retained_spawns("/usr/local/bin/marsh"), 0);
}

#[test]
fn warm_shell_reuses_validated_initialization_without_stock_calls() {
    let model = StockModel::new();
    let (adapter, shell, _) = ready_shell(&model);
    let calls = model.calls().len();
    assert!(!adapter.ensure_shell_vm(&shell.spec).unwrap().cold_started);
    assert_eq!(model.calls().len(), calls);
    assert_eq!(model.retained_spawns("/usr/local/bin/marsh"), 1);
}

#[test]
fn restarted_daemon_recovers_old_owned_shell_environment_generations() {
    let model = StockModel::new();
    let root = tempfile::tempdir().unwrap();
    let map = root.path().join("ownership.json");
    let first = model.adapter().with_vm_ownership(map.clone()).unwrap();
    let mut shell = ShellFixture::new();
    shell.spec.name = first.vm_name(VmPurpose::Shell, "shell:sbxenv:old").unwrap();
    let old = first.ensure_shell_vm(&shell.spec).unwrap();
    drop(first);
    let restarted = model.adapter().with_vm_ownership(map).unwrap();
    shell.spec.name = restarted
        .vm_name(VmPurpose::Shell, "shell:sbxenv:new")
        .unwrap();
    let recovered = restarted.shell_recovery_specs(&shell.spec);
    assert!(recovered.iter().any(|spec| spec.name == old.name));
    for spec in recovered {
        restarted.reset_shell_vm(&spec).unwrap();
    }
    assert!(model.vm(&old.name).is_none());
}

#[test]
fn shell_vm_is_not_ready_until_its_supervisor_acknowledges_the_generation() {
    let model = StockModel::new();
    model.answer_next_supervisor_with_wrong_generation();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::ShellLeaseLost(name)) if name == SHELL
    ));
    // Nothing was cached as ready: the next call starts a new supervisor.
    adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert_eq!(model.retained_spawns("/usr/local/bin/marsh"), 2);
}

#[test]
fn concurrent_cold_shell_initialization_creates_exactly_once() {
    let model = StockModel::new();
    let adapter = Arc::new(model.adapter());
    let shell = ShellFixture::new();
    let starts = [0, 1].map(|_| {
        let (adapter, spec) = (Arc::clone(&adapter), shell.spec.clone());
        thread::spawn(move || adapter.ensure_shell_vm(&spec))
    });
    let [first, second] = starts.map(|start| start.join().unwrap().unwrap());
    assert_ne!(first.cold_started, second.cold_started);
    assert_eq!(model.count("create"), 1);
}

fn shell_progress(adapter: &StockSbx, spec: &ShellVmSpec) -> Vec<ShellVmProgress> {
    let mut seen = Vec::new();
    adapter
        .ensure_shell_vm_with(spec, &mut |progress| {
            seen.push(progress);
            true
        })
        .unwrap();
    seen
}

#[test]
fn creating_or_replacing_the_shell_vm_reports_progress_but_a_warm_attach_does_not() {
    let model = StockModel::new();
    let root = tempfile::tempdir().unwrap();
    let map = root.path().join("ownership.json");
    let first = model.adapter().with_vm_ownership(map.clone()).unwrap();
    let mut shell = ShellFixture::new();
    shell.spec.name = first.vm_name(VmPurpose::Shell, "shell").unwrap();
    let creating = |replacing| ShellVmProgress::Creating {
        replacing,
        download: true,
    };
    assert_eq!(shell_progress(&first, &shell.spec), [creating(false)]);
    assert_eq!(shell_progress(&first, &shell.spec), []);
    drop(first);

    let upgraded = model.adapter().with_vm_ownership(map).unwrap();
    shell.spec.image =
        OciImage::parse(format!("dhi.example/shell@sha256:{}", "f".repeat(64))).unwrap();
    assert_eq!(shell_progress(&upgraded, &shell.spec), [creating(true)]);
}

#[test]
fn an_opener_blocked_on_another_shell_setup_reports_waiting_and_can_stop() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let (transition, _cleanup) =
        weak_rw_transition_lock(&adapter.grant_vm_transition_locks, shell.spec.name.clone());
    let setup = transition.write().unwrap();
    let mut waits = 0;
    let error = adapter
        .ensure_shell_vm_with(&shell.spec, &mut |progress| {
            assert_eq!(progress, ShellVmProgress::Waiting);
            waits += 1;
            waits < 3
        })
        .unwrap_err();
    assert!(matches!(error, SbxError::ShellMountAdmissionBusy));
    assert_eq!(waits, 3);
    assert_eq!(model.count("create"), 0);
    drop(setup);
    assert!(adapter.ensure_shell_vm(&shell.spec).unwrap().cold_started);
}

#[test]
fn a_lost_idle_supervisor_is_replaced_after_revalidating_the_vm() {
    let model = StockModel::new();
    let (adapter, shell, _) = ready_shell(&model);
    model.kill_supervisors(SHELL);
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert!(!vm.cold_started);
    assert_eq!(model.count("create"), 1);
    assert_eq!(model.retained_spawns("/usr/local/bin/marsh"), 2);
}

#[test]
fn a_changed_shell_artifact_is_reinstalled() {
    let model = StockModel::new();
    let (adapter, shell, _) = ready_shell(&model);
    fs::write(&shell.spec.shell_binary, b"rebuilt marsh shell").unwrap();
    adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert_eq!(
        model.vm(SHELL).unwrap().files["/usr/local/bin/marsh"],
        b"rebuilt marsh shell"
    );
}

#[test]
fn a_vanished_vm_with_a_dead_idle_supervisor_is_recreated() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    model.remove_vm(SHELL);
    model.kill_supervisors(SHELL);
    assert!(matches!(
        adapter.attach_shell(&vm, Path::new("/Users/alice/project"), false, None, &[]),
        Err(SbxError::ShellLeaseLost(_))
    ));
    assert!(adapter.ensure_shell_vm(&shell.spec).unwrap().cold_started);
    assert!(model.vm(SHELL).is_some());
}

/// Stock reports a VM missing with `Error: sandbox 'NAME' not found`
/// (captured from v0.47.0). That must drop the ready shell, not leave a
/// cached "warm" VM that no longer exists.
#[test]
fn a_stock_missing_vm_report_invalidates_the_ready_shell() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    model.remove_vm(SHELL);
    let relay = shell.dir.path().join("relay-binary");
    fs::write(&relay, b"relay").unwrap();
    assert!(matches!(
        adapter.launch_shell_relay(&vm, &relay, "session-1"),
        Err(SbxError::CommandFailed { .. })
    ));
    let recovered = adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert!(recovered.cold_started);
    assert!(model.vm(SHELL).is_some());
}

#[test]
fn shell_attach_preserves_natural_cwd_identity_environment_and_argv() {
    let model = StockModel::new();
    let (adapter, _, vm) = ready_shell(&model);
    let calls = model.calls().len();
    adapter
        .attach_shell(
            &vm,
            Path::new("/Users/alice/project"),
            true,
            Some(TerminalSize {
                rows: 47,
                columns: 123,
            }),
            &[OsString::from("-c"), OsString::from("printf hello")],
        )
        .unwrap();
    // One supervisor frame, no stock process for the session itself.
    assert_eq!(model.calls().len(), calls);
    let [spec] = model.wait_supervisor_starts(1).try_into().unwrap();
    let shell_supervisor::StartKind::Shell {
        record,
        uid,
        terminal,
    } = &spec.kind
    else {
        panic!("shell start expected")
    };
    let record = String::from_utf8(record.clone()).unwrap();
    assert!(record.starts_with("/run/marsh/501/") && record.ends_with("/shell"));
    assert_eq!((*uid, *terminal), (501, Some((47, 123))));
    assert_eq!(spec.program, b"/usr/local/bin/marsh");
    assert_eq!(spec.working_directory, b"/Users/alice/project");
    for (name, value) in [("HOME", "/Users/alice"), ("BASH_ENV", ""), ("ENV", "")] {
        assert!(
            spec.environment
                .contains(&(name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        );
    }
    assert!(spec.arguments.contains(&record.into_bytes()));
    assert!(
        spec.arguments
            .ends_with(&[b"-c".to_vec(), b"printf hello".to_vec()])
    );
}

#[test]
fn shell_attach_exposes_only_relay_paths_and_controls_in_band() {
    let model = StockModel::new();
    let (adapter, _, vm) = ready_shell(&model);
    let calls = model.calls().len();
    let attachment = adapter
        .attach_shell_with_relay(
            &vm,
            Path::new("/Users/alice/project"),
            false,
            None,
            &[],
            Some((
                Path::new("/run/marsh/501/session/s"),
                Path::new("/run/marsh/501/session/t"),
            )),
            &[],
        )
        .unwrap();
    attachment.control.signal(JobSignal::Interrupt).unwrap();
    attachment.control.cleanup_session().unwrap();
    let spec = model.wait_supervisor_starts(1).remove(0);
    assert_eq!(
        spec.kind,
        shell_supervisor::StartKind::Shell {
            record: b"/run/marsh/501/session/shell".to_vec(),
            uid: 501,
            terminal: None,
        }
    );
    for (name, value) in [
        ("MARSH_DAEMON_SOCKET", "/run/marsh/501/session/s"),
        ("MARSH_DAEMON_TOKEN", "/run/marsh/501/session/t"),
    ] {
        assert!(
            spec.environment
                .contains(&(name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        );
    }
    assert!(!format!("{spec:?}").contains("bearer"));
    // The signal is an attempt-keyed frame; cleanup after the reported exit
    // happened in-band; neither starts a stock process.
    let frames = model.supervisor_frames();
    assert!(frames.iter().any(|frame| matches!(
        frame,
        shell_supervisor::Down::Control { op: shell_supervisor::ControlOp::Signal(name), .. }
            if name == "INT"
    )));
    assert!(!frames.iter().any(|frame| matches!(
        frame,
        shell_supervisor::Down::Control {
            op: shell_supervisor::ControlOp::Cleanup,
            ..
        }
    )));
    assert_eq!(model.calls().len(), calls);
}

#[test]
fn lost_supervisor_with_a_live_session_is_uncertain_and_fences_the_vm() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let relay = shell.relay();
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    let mut session = adapter
        .launch_shell_relay(&vm, &relay, "session-1")
        .unwrap()
        .process;
    assert_eq!(session.process.try_wait().unwrap(), None);
    let calls = model.calls().len();

    // The single retained transport dies with a started attempt.
    model.kill_supervisors(SHELL);
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::QuarantinedShellVm(name)) if name == SHELL
    ));
    assert!(session.process.try_wait().is_err());
    assert!(session.control.cleanup_session().is_err());
    // Never replayed or replaced underneath the uncertain session.
    assert_eq!(model.calls().len(), calls);
}

#[test]
fn quarantined_shell_rejects_preparation_and_attach_before_stock_effects() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let project = shell.project();
    adapter.quarantine_shell(
        &vm,
        vec![grant(project, "/project", MountAccess::ReadWrite)],
    );
    let calls = model.calls().len();
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::QuarantinedShellVm(_))
    ));
    assert!(matches!(
        adapter.attach_shell(&vm, Path::new("/Users/alice"), false, None, &[]),
        Err(SbxError::QuarantinedShellVm(_))
    ));
    assert_eq!(model.calls().len(), calls);
}

#[test]
fn shell_grants_are_flat_stock_mounts_bound_at_their_natural_paths() {
    for project_name in ["project", "project:colon,equals=value"] {
        let model = StockModel::new();
        let (adapter, shell, vm) = ready_shell(&model);
        let project = directory(shell.dir.path(), project_name);
        let selected = shell.selected_home();
        let grants = shell_grants(&project, &selected);

        adapter.prepare_shell_mounts(&vm, &grants).unwrap();
        let (flat_project, flat_home) = (flat(&grants[0]), flat(&grants[1]));
        let guest = model.vm(SHELL).unwrap();
        assert_eq!(
            guest.mounts,
            BTreeMap::from([
                (flat_project.clone(), (project.clone(), "rw".to_owned())),
                (flat_home.clone(), (selected, "rw".to_owned())),
            ]),
            "{project_name}"
        );
        assert_eq!(
            guest.binds,
            BTreeMap::from([
                (project, (flat_project, false)),
                (PathBuf::from("/Users/alice"), (flat_home, false)),
            ]),
            "{project_name}"
        );
    }
}

/// Stock sbx 0.56 refuses a live mount nested in another mount. The project
/// under the selected home opens anyway: stock mounts both flat, and the VM's
/// supervisor binds the home, then the project, at their natural paths.
#[test]
fn a_project_nested_under_the_guest_home_opens_through_flat_mounts_and_binds() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let nested = directory(shell.dir.path(), "nested");
    let selected = shell.selected_home();
    // The caller's order: the grants arrive in any order and bind by depth.
    let grants = vec![
        grant(nested.clone(), "/Users/alice/proj", MountAccess::ReadWrite),
        grant(selected.clone(), "/Users/alice", MountAccess::ReadWrite),
    ];
    let (flat_project, flat_home) = (flat(&grants[0]), flat(&grants[1]));
    let setup = model.calls().len();

    let mounts = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    assert_eq!(
        mount_log(&model).into_iter().collect::<Vec<_>>(),
        [
            format!("mount {}", flat_home.display()),
            "bind /Users/alice".to_owned(),
            format!("mount {}", flat_project.display()),
            "bind /Users/alice/proj".to_owned(),
        ]
    );
    let guest = model.vm(SHELL).unwrap();
    assert_eq!(
        guest.mounts,
        BTreeMap::from([
            (flat_home.clone(), (selected, "rw".to_owned())),
            (flat_project.clone(), (nested, "rw".to_owned())),
        ])
    );
    assert_eq!(
        guest.binds,
        BTreeMap::from([
            (PathBuf::from("/Users/alice"), (flat_home, false)),
            (PathBuf::from("/Users/alice/proj"), (flat_project, false)),
        ])
    );
    // No stock mount of a shell VM ever takes a natural target.
    for call in model.calls()[setup..]
        .iter()
        .filter(|call| call.verb() == "mount")
    {
        let target = call.args[2].split(':').nth(1).unwrap();
        assert!(
            target.starts_with("/run/marsh/grants/shell/") && target.len() == 24 + 64,
            "{call:?}"
        );
    }
    assert!(
        guest
            .mounts
            .keys()
            .all(|target| target.starts_with("/run/marsh/grants/shell/"))
    );
    adapter.revoke_shell_mounts(&mounts).unwrap();
}

#[test]
fn a_read_only_grant_is_bound_read_only() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let grants = vec![grant(
        shell.project(),
        "/Users/alice/readonly",
        MountAccess::ReadOnly,
    )];
    adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    let guest = model.vm(SHELL).unwrap();
    assert_eq!(
        guest.mounts[&flat(&grants[0])].1,
        "ro",
        "stock mounts it read-only"
    );
    assert_eq!(
        guest.binds[Path::new("/Users/alice/readonly")],
        (flat(&grants[0]), true)
    );
}

#[test]
fn the_flat_target_follows_every_part_of_the_grant_and_has_the_shape_the_guest_accepts() {
    let shell = ShellFixture::new();
    let rw = grant(shell.project(), "/Users/alice/p", MountAccess::ReadWrite);
    let target = flat(&rw);
    let name = target
        .strip_prefix("/run/marsh/grants/shell")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{target:?}"
    );
    assert_eq!(target, flat(&rw), "stable");
    let ro = grant(shell.project(), "/Users/alice/p", MountAccess::ReadOnly);
    let elsewhere = grant(shell.project(), "/Users/alice/q", MountAccess::ReadWrite);
    let other_source = grant(
        shell.selected_home(),
        "/Users/alice/p",
        MountAccess::ReadWrite,
    );
    for different in [&ro, &elsewhere, &other_source] {
        assert_ne!(flat(different), target);
    }
}

/// Stock's overlap refusal changes nothing, so it fences no VM. Here the
/// refused target is a flat shell grant path.
#[test]
fn a_stock_overlap_refusal_of_a_flat_mount_does_not_quarantine() {
    let model = StockModel::new();
    let (adapter, shell, vm, grants) = shell_with_grants(&model);
    model.fault(
        verb("mount"),
        Fault::Respond(failure(&corpus::mount_overlap_stderr(
            Path::new("/run/marsh/grants/shell/other"),
            false,
        ))),
    );
    let error = adapter.prepare_shell_mounts(&vm, &grants).unwrap_err();
    assert!(
        matches!(&error, SbxError::CommandFailed { stderr, .. }
            if stderr.contains("cannot mount while another volume is mounted on")),
        "{error}"
    );
    let refused = &model.calls_of("mount")[0];
    assert!(
        refused.args[2].starts_with(".:/run/marsh/grants/shell/"),
        "{refused:?}"
    );
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    assert!(model.vm(SHELL).unwrap().binds.is_empty());
    assert!(!adapter.shell_vm_in_use(SHELL), "no owner leaked");

    adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    assert_eq!(model.vm(SHELL).unwrap().binds.len(), 2);
    drop(shell);
}

#[test]
fn a_refused_bind_fails_cleanly_keeps_the_flat_mount_and_is_retried_by_the_next_open() {
    let model = StockModel::new();
    let (adapter, shell, vm, grants) = shell_with_grants(&model);
    model.fault_mount(
        "bind",
        MountFault::Refuse("/Users/alice is already a different mount".into()),
    );

    let error = adapter.prepare_shell_mounts(&vm, &grants).unwrap_err();
    assert_eq!(
        error.to_string(),
        "shell VM cannot bind /Users/alice at its Mac path: /Users/alice is already a different mount"
    );
    assert!(matches!(error, SbxError::ShellMountBindRefused { .. }));
    // Not quarantined, no owner held, and the flat mount stays, idle.
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    assert!(!adapter.shell_vm_in_use(SHELL), "no owner leaked");
    assert_eq!(
        model.vm(SHELL).unwrap().mounts.keys().collect::<Vec<_>>(),
        [&flat(&grants[1])]
    );
    assert!(model.vm(SHELL).unwrap().binds.is_empty());

    // The next open binds again, without mounting again.
    let mounts = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    assert_eq!(model.count("mount"), 2, "the home's flat mount is reused");
    assert_eq!(model.vm(SHELL).unwrap().binds.len(), 2);
    adapter.revoke_shell_mounts(&mounts).unwrap();
    assert!(adapter.reset_shell_vm(&shell.spec).unwrap());
}

#[test]
fn an_uncertain_bind_or_a_dropped_transport_quarantines_the_vm() {
    for fault in [
        MountFault::Uncertain("detach failed".into()),
        MountFault::DropAfterApply,
    ] {
        let model = StockModel::new();
        let (adapter, shell, vm, grants) = shell_with_grants(&model);
        model.fault_mount("bind", fault.clone());
        let error = adapter.prepare_shell_mounts(&vm, &grants).unwrap_err();
        assert!(
            matches!(error, SbxError::ShellMountCleanupUncertain(_)),
            "{fault:?}: {error}"
        );
        assert!(
            matches!(
                adapter.reject_quarantined_shell(SHELL),
                Err(SbxError::QuarantinedShellVm(_))
            ),
            "{fault:?}"
        );
        assert!(matches!(
            adapter.ensure_shell_vm(&shell.spec),
            Err(SbxError::QuarantinedShellVm(_))
        ));
    }
}

#[test]
fn a_bind_without_a_live_supervisor_sends_nothing_and_fails_cleanly() {
    let model = StockModel::new();
    let (adapter, _shell, vm, grants) = shell_with_grants(&model);
    model.kill_supervisors(SHELL);
    wait_until("the supervisor is seen lost", || {
        adapter.shell_supervisor(SHELL).is_err()
    });
    let error = adapter.prepare_shell_mounts(&vm, &grants).unwrap_err();
    assert!(matches!(error, SbxError::ShellLeaseLost(_)), "{error}");
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    assert!(!adapter.shell_vm_in_use(SHELL), "no owner leaked");
    assert_eq!(model.count("bind"), 0);
}

#[test]
fn evicting_an_idle_mount_unbinds_before_the_stock_umount() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let project = shell.project();
    let before = grant(
        project.clone(),
        project.to_str().unwrap(),
        MountAccess::ReadWrite,
    );
    let mounts = adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&before))
        .unwrap();
    adapter.revoke_shell_mounts(&mounts).unwrap();
    let old_flat = flat(&before);

    // The project directory is replaced: the idle mount's source changed.
    fs::rename(&project, shell.dir.path().join("moved-project")).unwrap();
    fs::create_dir(&project).unwrap();
    let after = grant(
        project.clone(),
        project.to_str().unwrap(),
        MountAccess::ReadWrite,
    );
    assert_ne!(flat(&after), old_flat);
    adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
        .unwrap();

    let natural = project.display();
    assert_eq!(
        mount_log(&model),
        [
            format!("mount {}", old_flat.display()),
            format!("bind {natural}"),
            format!("unbind {natural}"),
            format!("umount {}", old_flat.display()),
            format!("mount {}", flat(&after).display()),
            format!("bind {natural}"),
        ]
    );
    let guest = model.vm(SHELL).unwrap();
    assert_eq!(guest.mounts.keys().collect::<Vec<_>>(), [&flat(&after)]);
    assert_eq!(guest.binds[&project].0, flat(&after));
}

/// A guest refuses an unbind only when it cannot look: a malformed request, a
/// flat mount that is not there, not a mount root or not in the mount table,
/// an unreadable mount table, or a kernel without mount IDs. None proves that
/// no bind remains.
#[test]
fn a_refused_unbind_never_unmounts_and_is_uncertain() {
    for fault in [
        MountFault::Refuse("the shell grant mount is not a mount root".into()),
        MountFault::Uncertain("detach failed".into()),
        MountFault::DropAfterApply,
    ] {
        let model = StockModel::new();
        let (adapter, shell, vm) = ready_shell(&model);
        let project = shell.project();
        let before = grant(
            project.clone(),
            project.to_str().unwrap(),
            MountAccess::ReadWrite,
        );
        let mounts = adapter
            .prepare_shell_mounts(&vm, std::slice::from_ref(&before))
            .unwrap();
        adapter.revoke_shell_mounts(&mounts).unwrap();
        fs::rename(&project, shell.dir.path().join("moved-project")).unwrap();
        fs::create_dir(&project).unwrap();
        let after = grant(
            project.clone(),
            project.to_str().unwrap(),
            MountAccess::ReadWrite,
        );

        model.fault_mount("unbind", fault.clone());
        let error = adapter
            .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
            .unwrap_err();
        assert!(
            matches!(error, SbxError::ShellMountCleanupUncertain(_)),
            "{fault:?}: {error}"
        );
        assert_eq!(model.count("umount"), 0, "{fault:?}");
        assert!(model.vm(SHELL).unwrap().mounts.contains_key(&flat(&before)));
        assert!(matches!(
            adapter.reject_quarantined_shell(SHELL),
            Err(SbxError::QuarantinedShellVm(_))
        ));
    }
}

/// The idle mount of a project whose directory is then replaced: a retained
/// mount with an owner-less bind, and a grant of the same natural path whose
/// source identity differs.
struct ReplacedSource {
    adapter: StockSbx,
    shell: ShellFixture,
    vm: ReadyShellVm,
    project: PathBuf,
    before: AdmittedHostGrant,
    after: AdmittedHostGrant,
}

fn idle_mount_with_replaced_source(model: &Arc<StockModel>) -> ReplacedSource {
    let (adapter, shell, vm) = ready_shell(model);
    let project = shell.project();
    let natural = project.to_str().unwrap();
    let before = grant(project.clone(), natural, MountAccess::ReadWrite);
    let mounts = adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&before))
        .unwrap();
    adapter.revoke_shell_mounts(&mounts).unwrap();
    fs::rename(&project, shell.dir.path().join("moved-project")).unwrap();
    fs::create_dir(&project).unwrap();
    let after = grant(project.clone(), natural, MountAccess::ReadWrite);
    assert_ne!(flat(&after), flat(&before));
    ReplacedSource {
        adapter,
        shell,
        vm,
        project,
        before,
        after,
    }
}

/// A shell VM outlives the daemon that bound its mounts, and the binds stay.
/// The next daemon knows no reference for them. When the source changes, its
/// new flat mount must replace the stale bind at the natural path instead of
/// being refused for good.
#[test]
fn a_new_daemon_replaces_the_stale_bind_its_predecessor_left_behind() {
    let model = StockModel::new();
    let root = tempfile::tempdir().unwrap();
    let map = root.path().join("ownership.json");
    let first = model.adapter().with_vm_ownership(map.clone()).unwrap();
    let mut shell = ShellFixture::new();
    shell.spec.name = first.vm_name(VmPurpose::Shell, "shell:swap").unwrap();
    let name = shell.spec.name.clone();
    let vm = first.ensure_shell_vm(&shell.spec).unwrap();
    let project = shell.project();
    let natural = project.to_str().unwrap();
    let before = grant(project.clone(), natural, MountAccess::ReadWrite);
    let mounts = first
        .prepare_shell_mounts(&vm, std::slice::from_ref(&before))
        .unwrap();
    first.revoke_shell_mounts(&mounts).unwrap();
    drop(first);
    assert_eq!(
        model.vm(&name).unwrap().binds[&project].0,
        flat(&before),
        "the bind outlives the daemon that made it"
    );

    // The project directory is replaced while no daemon holds a reference.
    fs::rename(&project, shell.dir.path().join("moved-project")).unwrap();
    fs::create_dir(&project).unwrap();
    let after = grant(project.clone(), natural, MountAccess::ReadWrite);
    let second = model.adapter().with_vm_ownership(map).unwrap();
    let vm = second.ensure_shell_vm(&shell.spec).unwrap();
    assert!(!vm.cold_started, "the VM is reused");
    let marker = mount_log(&model).len();
    second
        .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
        .unwrap();

    assert_eq!(
        mount_log(&model)[marker..],
        [
            format!("mount {}", flat(&after).display()),
            format!("bind {natural}"),
        ],
        "a new flat mount, bound over the stale bind; nothing to unbind"
    );
    assert_eq!(model.vm(&name).unwrap().binds[&project].0, flat(&after));
    assert!(second.reject_quarantined_shell(&name).is_ok());
}

/// An unbind that never reached the guest changed nothing: the mount stays,
/// idle and retained, and the VM is not fenced.
#[test]
fn an_eviction_whose_unbind_was_never_sent_keeps_the_mount_and_fences_nothing() {
    let model = StockModel::new();
    let ReplacedSource {
        adapter,
        shell,
        vm,
        project,
        before,
        after,
    } = idle_mount_with_replaced_source(&model);
    let kept = |model: &StockModel| {
        let guest = model.vm(SHELL).unwrap();
        assert!(guest.mounts.contains_key(&flat(&before)));
        assert_eq!(guest.binds[&project].0, flat(&before));
        assert_eq!(model.count("umount"), 0, "stock's umount is never issued");
        assert_eq!(model.count("unbind"), 0, "nothing reached the guest");
    };

    // The lease is gone while the VM runs.
    model.kill_supervisors(SHELL);
    wait_until("the supervisor is seen lost", || {
        adapter.shell_supervisor(SHELL).is_err()
    });
    let error = adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
        .unwrap_err();
    assert!(
        matches!(&error, SbxError::HostGrantFence(detail) if detail.contains("overlaps active grant")),
        "the idle mount stays, so the new source still overlaps it: {error}"
    );
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    kept(&model);

    // An exhausted deadline never sends either.
    let key = (SHELL.to_owned(), project.clone(), project.clone());
    let reference = adapter.shell_mount_references.lock().unwrap()[&key].clone();
    assert!(
        !adapter
            .evict_idle_shell_mount(&key, &reference, Instant::now())
            .unwrap()
    );
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    kept(&model);

    // With its supervisor back, the same eviction goes through.
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
        .unwrap();
    assert_eq!(model.count("unbind"), 1);
    assert_eq!(model.count("umount"), 1);
    assert_eq!(model.vm(SHELL).unwrap().binds[&project].0, flat(&after));
}

/// A request is sent whatever the deadline left, with a window of its own: a
/// slow stock mount must not turn a healthy bind into an unverified one. A
/// request the transport certainly never carried changed nothing.
#[test]
fn a_mount_request_is_sent_past_its_deadline_and_a_dead_transport_is_a_lost_lease() {
    let model = StockModel::new();
    let ReplacedSource {
        adapter,
        project,
        before,
        ..
    } = idle_mount_with_replaced_source(&model);
    let lease = adapter.shell_supervisor(SHELL).unwrap();
    let unbind = || shell_supervisor::MountOp::Unbind {
        flat: flat(&before).as_os_str().as_bytes().to_vec(),
        natural: project.as_os_str().as_bytes().to_vec(),
    };
    let expired = Instant::now();
    assert!(matches!(
        StockSbx::send_shell_mount(&lease, SHELL, unbind(), expired),
        Ok(shell_supervisor::MountOutcome::Done)
    ));
    assert!(model.vm(SHELL).unwrap().binds.is_empty());

    lease.shutdown();
    assert!(matches!(
        StockSbx::send_shell_mount(&lease, SHELL, unbind(), Instant::now()),
        Err(SbxError::ShellLeaseLost(name)) if name == SHELL
    ));
    assert_eq!(
        model.count("unbind"),
        1,
        "the second request was never sent"
    );
}

/// A bind that was refused leaves an idle mount with no bind. Evicting it
/// later finds no bind of the flat mount anywhere: that is `Done`, and the
/// stock umount proceeds without fencing the VM.
#[test]
fn evicting_a_mount_that_was_never_bound_unmounts_it_without_fencing() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let project = shell.project();
    let natural = project.to_str().unwrap();
    let before = grant(project.clone(), natural, MountAccess::ReadWrite);
    model.fault_mount(
        "bind",
        MountFault::Refuse("the natural path holds another mount".into()),
    );
    let refused = adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&before))
        .unwrap_err();
    assert!(matches!(refused, SbxError::ShellMountBindRefused { .. }));
    assert!(model.vm(SHELL).unwrap().binds.is_empty());

    fs::rename(&project, shell.dir.path().join("moved-project")).unwrap();
    fs::create_dir(&project).unwrap();
    let after = grant(project.clone(), natural, MountAccess::ReadWrite);
    adapter
        .prepare_shell_mounts(&vm, std::slice::from_ref(&after))
        .unwrap();

    assert_eq!(
        mount_log(&model),
        [
            format!("mount {}", flat(&before).display()),
            format!("bind {natural}"),
            format!("unbind {natural}"),
            format!("umount {}", flat(&before).display()),
            format!("mount {}", flat(&after).display()),
            format!("bind {natural}"),
        ]
    );
    assert!(adapter.reject_quarantined_shell(SHELL).is_ok());
    assert_eq!(model.vm(SHELL).unwrap().binds[&project].0, flat(&after));
}

#[test]
fn a_restarted_vm_loses_its_binds_and_the_next_open_binds_the_retained_mounts_again() {
    let model = StockModel::new();
    let (adapter, shell, vm, grants) = shell_with_grants(&model);
    let nested = grant(
        directory(shell.dir.path(), "nested"),
        "/Users/alice/proj",
        MountAccess::ReadWrite,
    );
    let grants = [grants[1].clone(), nested];
    let first = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    adapter.revoke_shell_mounts(&first).unwrap();
    let bound = model.vm(SHELL).unwrap().binds;
    assert_eq!(bound.len(), 2);

    model.restart_vm(SHELL);
    assert!(model.vm(SHELL).unwrap().binds.is_empty());
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    let marker = mount_log(&model).len();
    adapter.prepare_shell_mounts(&vm, &grants).unwrap();

    // No stock mount again: sbx restored its saved mounts. The binds return
    // in depth order.
    assert_eq!(
        mount_log(&model)[marker..],
        ["bind /Users/alice", "bind /Users/alice/proj"]
    );
    assert_eq!(model.vm(SHELL).unwrap().binds, bound);
}

#[test]
fn admitted_shell_mount_rejects_a_replaced_source_before_mount() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    model.seed_owned(&adapter, SHELL);
    let project = shell.project();
    let grants = shell_grants(&project, &shell.selected_home());
    fs::rename(&project, shell.dir.path().join("admitted-project")).unwrap();
    fs::create_dir(&project).unwrap();

    assert!(matches!(
        adapter.prepare_shell_mounts(&shell_vm(SHELL), &grants),
        Err(SbxError::SourceChanged(path)) if path == project
    ));
    assert_eq!(model.mutations(), 0);
}

#[test]
fn shell_mounts_are_retained_after_release_until_the_vm_is_reset() {
    let model = StockModel::new();
    let (adapter, shell, vm, grants) = shell_with_grants(&model);

    let first = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    let second = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    adapter.revoke_shell_mounts(&first).unwrap();
    adapter.revoke_shell_mounts(&second).unwrap();
    assert_eq!(model.vm(SHELL).unwrap().mounts.len(), 2);
    let again = adapter.prepare_shell_mounts(&vm, &grants).unwrap();
    adapter.revoke_shell_mounts(&again).unwrap();
    assert_eq!(model.count("mount"), 2);
    assert_eq!(model.count("umount"), 0);
    // The stock mounts are kept, but each acquisition binds again.
    assert_eq!(model.count("bind"), 6);

    assert!(adapter.reset_shell_vm(&shell.spec).unwrap());
    assert!(model.vm(SHELL).is_none());
}

#[test]
fn cold_shell_co_installs_the_packaged_relay() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let relay = shell.relay();
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert_eq!(model.vm(SHELL).unwrap().files[RELAY_PATH], b"relay");
    let calls = model.calls().len();
    adapter
        .launch_shell_relay(&vm, &relay, "session-1")
        .unwrap();
    assert_eq!(model.calls().len(), calls, "relay already installed");
}

#[test]
fn relays_run_as_supervisor_children_on_private_per_session_paths() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let relay = shell.relay();
    let vm = adapter.ensure_shell_vm(&shell.spec).unwrap();
    let calls = model.calls().len();
    let launches = ["session-1", "session-2"]
        .map(|session| adapter.launch_shell_relay(&vm, &relay, session).unwrap());
    assert_eq!(
        model.calls().len(),
        calls,
        "warm relay launch adds no stock call"
    );

    let starts = model.wait_supervisor_starts(2);
    for ((launch, spec), session) in launches.iter().zip(&starts).zip(["session-1", "session-2"]) {
        let socket = format!("/run/marsh/501/{session}/s");
        let token = format!("/run/marsh/501/{session}/t");
        assert_eq!(launch.socket_path, Path::new(&socket));
        assert_eq!(launch.token_path, Path::new(&token));
        assert_eq!(
            spec.kind,
            shell_supervisor::StartKind::Child { uid: 501, gid: 20 }
        );
        assert_eq!(spec.program, RELAY_PATH.as_bytes());
        // Paths only: the token itself never crosses as an argument.
        assert_eq!(spec.arguments, [socket.into_bytes(), token.into_bytes()]);
        assert_eq!(
            spec.environment,
            [] as [(std::vec::Vec<u8>, std::vec::Vec<u8>); 0]
        );
    }
}

#[test]
fn parallel_relay_launches_install_one_complete_artifact() {
    let model = StockModel::new();
    let (adapter, shell, vm) = ready_shell(&model);
    let adapter = Arc::new(adapter);
    let relay = shell.dir.path().join("relay-binary");
    fs::write(&relay, b"relay").unwrap();
    let copies = model.count("cp");
    let copying = model.gate(verb("cp"));
    let start = Arc::new(Barrier::new(8));
    let launches = (0..8)
        .map(|index| {
            let (adapter, relay, vm, start) = (
                Arc::clone(&adapter),
                relay.clone(),
                vm.clone(),
                Arc::clone(&start),
            );
            thread::spawn(move || {
                start.wait();
                adapter
                    .launch_shell_relay(&vm, &relay, &format!("session-{index}"))
                    .map(drop)
            })
        })
        .collect::<Vec<_>>();
    copying.wait_entered(1);
    copying.release();
    for launch in launches {
        launch.join().unwrap().unwrap();
    }
    assert_eq!(model.count("cp"), copies + 1);
    assert_eq!(model.vm(SHELL).unwrap().files[RELAY_PATH], b"relay");
}

#[test]
fn shell_reset_removes_only_the_exact_owned_vm() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    model.seed_owned(&adapter, SHELL);
    model.seed_vm("marsh-shell-other");

    assert!(adapter.reset_shell_vm(&shell.spec).unwrap());
    assert_eq!(model.vm_names(), ["marsh-shell-other"]);
    assert_eq!(adapter.ownership.uuid(SHELL), None);
}

#[test]
fn shell_reset_refuses_a_foreign_vm_and_an_expired_deadline_before_any_effect() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    assert!(matches!(
        adapter.reset_shell_vm_before(&shell.spec, Instant::now()),
        Err(SbxError::LifecycleDeadline {
            operation: "shell reset admission"
        })
    ));
    assert!(model.calls().is_empty());

    model.seed_vm(SHELL);
    assert!(matches!(
        adapter.reset_shell_vm(&shell.spec),
        Err(SbxError::ForeignVm(_))
    ));
    assert_eq!(model.mutations(), 0);
    assert!(model.vm(SHELL).is_some());
}

/// What the user reads when the command exited but a helper held its output:
/// the drain failure's own text with the captured output, never "timed out
/// after ...".
fn assert_drain_message(error: &SbxError, operation: &str) {
    let message = error.to_string();
    assert!(matches!(error, SbxError::OutputDrain { .. }), "{message}");
    assert!(
        message.starts_with(&format!(
            "stock SBX {operation}: the command exited (status Some(0))"
        )) && message.contains("output pipes stayed open for 2s (a helper process holds them)")
            && message.contains("captured 7 bytes of stdout and 11 of stderr")
            && message.contains("pulling image"),
        "{message}"
    );
    assert!(!message.contains("timed out after"), "{message}");
}

#[test]
fn shell_create_drain_failure_keeps_its_own_message() {
    let model = StockModel::new();
    model.fault(verb("create"), Fault::OutputDrain { applied: false });
    let error = model
        .adapter()
        .ensure_shell_vm(&ShellFixture::new().spec)
        .unwrap_err();
    assert_drain_message(&error, "create shell VM");
}

#[test]
fn shell_create_timeout_is_typed_and_a_later_open_retries() {
    let model = StockModel::new();
    model.fault(verb("create"), Fault::TimedOut { applied: false });
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::PreparationTimeout {
            operation: "create shell VM",
            ..
        })
    ));
    assert!(adapter.ensure_shell_vm(&shell.spec).unwrap().cold_started);
    assert_eq!(model.count("create"), 2);
}

/// Stock resolves a locally loaded template only by tag: creation selects the
/// import tag and the created VM must report the pinned digest.
#[test]
fn local_shell_template_is_created_by_tag_and_a_digest_mismatch_is_removed() {
    let model = StockModel::new();
    let tag = format!("sha256-{}", "c".repeat(64));
    let reference = format!("docker.io/library/marsh-shell-local:{tag}");
    model.add_template(&reference, &format!("sha256:{}", "b".repeat(64)));
    let adapter = model.adapter();
    let mut shell = ShellFixture::new();
    shell.spec.image = OciImage::parse(format!("{reference}@sha256:{}", "a".repeat(64))).unwrap();

    let error = adapter.ensure_shell_vm(&shell.spec).unwrap_err();
    assert!(error.to_string().contains("did not resolve"), "{error}");
    let create = &model.calls_of("create")[0];
    assert_eq!(create.value("--template"), Some(reference.as_str()));
    assert_eq!(create.value("--pull"), Some("never"));
    assert!(model.vm(SHELL).is_none());
}

#[test]
fn shell_setup_script_is_valid_shell_and_adds_the_proxy_ca_without_blocking_startup() {
    let syntax = std::process::Command::new("sh")
        .args(["-n", "-c", SHELL_SETUP_SCRIPT])
        .status()
        .unwrap();
    assert!(syntax.success(), "the shell setup script must parse");
    assert!(
        SHELL_SETUP_SCRIPT.contains("/usr/local/share/ca-certificates/docker-sandboxes-proxy.crt")
    );
    assert!(SHELL_SETUP_SCRIPT.contains("command -v update-ca-certificates"));
    // A failure to add the CA is reported and never fails the setup (it runs under `set -eu`).
    assert!(SHELL_SETUP_SCRIPT.contains("could not add the sandbox proxy CA' >&2; fi;"));
}

#[test]
fn a_restarted_daemon_with_another_shell_image_replaces_its_owned_shell_vm() {
    let model = StockModel::new();
    let root = tempfile::tempdir().unwrap();
    let map = root.path().join("ownership.json");
    let first = model.adapter().with_vm_ownership(map.clone()).unwrap();
    let mut shell = ShellFixture::new();
    shell.spec.name = first.vm_name(VmPurpose::Shell, "shell").unwrap();
    first.ensure_shell_vm(&shell.spec).unwrap();
    let old = model.vm(&shell.spec.name).unwrap().id;
    drop(first);

    // An upgrade (or a dev build on the same scope) brings another shell image
    // under the same persisted name.
    let upgraded = model.adapter().with_vm_ownership(map.clone()).unwrap();
    assert_eq!(
        upgraded.vm_name(VmPurpose::Shell, "shell").unwrap(),
        shell.spec.name
    );
    shell.spec.image =
        OciImage::parse(format!("dhi.example/shell@sha256:{}", "f".repeat(64))).unwrap();
    let vm = upgraded.ensure_shell_vm(&shell.spec).unwrap();
    assert!(vm.cold_started);
    let guest = model.vm(&shell.spec.name).unwrap();
    assert_ne!(guest.id, old);
    let marker =
        serde_json::from_slice::<OwnedWorkerMarker>(&guest.files["/var/lib/marsh/worker.json"])
            .unwrap();
    assert_eq!(
        marker.profile,
        shell_marker(&shell.spec.name, shell.spec.image.as_str())
    );
    // The replacement is recorded durably under the same name.
    let reloaded = model.adapter().with_vm_ownership(map).unwrap();
    assert_eq!(reloaded.ownership.uuid(&shell.spec.name), Some(guest.id));
}

/// A shell VM keeps the project and home mounts of every session it served,
/// at their flat paths. Once a project is deleted, stock refuses to start the
/// stopped VM; the next daemon drops that saved mount and reuses the VM (or
/// replaces it, for another shell image), instead of calling it foreign.
#[test]
fn a_stopped_shell_vm_whose_project_was_deleted_starts_again_for_the_next_daemon() {
    for another_image in [false, true] {
        let model = StockModel::new();
        let root = tempfile::tempdir().unwrap();
        let map = root.path().join("ownership.json");
        let first = model.adapter().with_vm_ownership(map.clone()).unwrap();
        let mut shell = ShellFixture::new();
        shell.spec.name = first.vm_name(VmPurpose::Shell, "shell").unwrap();
        let name = shell.spec.name.clone();
        let ready = first.ensure_shell_vm(&shell.spec).unwrap();
        let project = shell.project();
        let selected = shell.selected_home();
        let grants = shell_grants(&project, &selected);
        let (flat_project, flat_home) = (flat(&grants[0]), flat(&grants[1]));
        let mounts = first.prepare_shell_mounts(&ready, &grants).unwrap();
        first.revoke_shell_mounts(&mounts).unwrap();
        let id = model.vm(&name).unwrap().id;
        drop(first);
        fs::remove_dir_all(&project).unwrap();
        model.with_vm(&name, |vm| vm.running = false);

        let next = model.adapter().with_vm_ownership(map).unwrap();
        if another_image {
            shell.spec.image =
                OciImage::parse(format!("dhi.example/shell@sha256:{}", "d".repeat(64))).unwrap();
        }
        let vm = next.ensure_shell_vm(&shell.spec).unwrap();
        assert_eq!(vm.cold_started, another_image);
        assert_eq!(model.vm(&name).unwrap().id == id, !another_image);
        let mounts = model.vm(&name).unwrap().mounts;
        assert!(!mounts.contains_key(&flat_project), "{mounts:?}");
        assert_eq!(mounts.contains_key(&flat_home), !another_image);
    }
}

#[test]
fn a_lost_shell_mount_held_by_a_session_is_never_dropped() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let ready = adapter.ensure_shell_vm(&shell.spec).unwrap();
    let project = shell.project();
    let grants = shell_grants(&project, &shell.selected_home());
    let _held = adapter.prepare_shell_mounts(&ready, &grants).unwrap();
    fs::remove_dir_all(&project).unwrap();
    model.with_vm(SHELL, |vm| vm.running = false);
    let mounts = model.vm(SHELL).unwrap().mounts.len();
    // Stock names the saved mount by its flat target.
    assert!(matches!(
        adapter.drop_lost_shell_mount(SHELL, &project, &flat(&grants[0])),
        Err(SbxError::UnreadableVm { detail, .. }) if detail.contains("still holds the mount")
    ));
    assert_eq!(model.vm(SHELL).unwrap().mounts.len(), mounts);
}

/// A shell VM an older marsh made has its project and home saved as natural
/// stock mounts, which stock sbx 0.56 cannot nest. Its marker lacks the
/// layout tag, so it reads as another generation of this shell: replaced by
/// its exact UUID, and the new guest binary is installed before its
/// supervisor starts.
#[test]
fn a_shell_vm_whose_marker_lacks_the_mount_layout_is_replaced() {
    let model = StockModel::new();
    let (adapter, shell, _) = ready_shell(&model);
    let old = model.vm(SHELL).unwrap().id;
    let image = shell.spec.image.as_str();
    model.with_vm(SHELL, |vm| {
        vm.files.insert(
            "/var/lib/marsh/worker.json".into(),
            serde_json::to_vec(&serde_json::json!({
                "schema": "marsh.worker/v1",
                "profile": format!("shell:{SHELL}:{image}"),
                "basis": KIT_VM_BASIS,
            }))
            .unwrap(),
        );
        vm.mounts.insert(
            "/Users/alice".into(),
            (shell.selected_home(), "rw".to_owned()),
        );
    });
    model.kill_supervisors(SHELL);

    let replaced = adapter.ensure_shell_vm(&shell.spec).unwrap();
    assert!(replaced.cold_started);
    let guest = model.vm(SHELL).unwrap();
    assert_ne!(guest.id, old);
    assert!(guest.mounts.is_empty(), "the natural mounts went with it");
    assert_eq!(guest.files["/usr/local/bin/marsh"], b"marsh shell");
    let marker =
        serde_json::from_slice::<OwnedWorkerMarker>(&guest.files["/var/lib/marsh/worker.json"])
            .unwrap();
    assert_eq!(marker.profile, shell_marker(SHELL, image));
    assert!(marker.profile.ends_with(SHELL_MOUNT_LAYOUT_TAG));
    assert_eq!(model.count("rm"), 1);
    // The replacement's supervisor started from the freshly installed binary.
    let calls = model.calls();
    let installed = calls.iter().rposition(|call| call.verb() == "cp").unwrap();
    let supervisor = calls
        .iter()
        .rposition(|call| call.guest().contains(&"--internal-supervisor"))
        .unwrap();
    assert!(installed < supervisor);
}

#[test]
fn an_owned_shell_vm_without_its_own_marker_still_fails_closed() {
    let model = StockModel::new();
    let adapter = model.adapter();
    let shell = ShellFixture::new();
    let id = model.seed_owned(&adapter, SHELL);
    // No marker at all: never replaced.
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::IncompatibleVm { .. })
    ));
    // Another name's shell marker: never replaced either.
    let other = serde_json::json!({
        "schema": "marsh.worker/v1",
        "profile": format!("shell:marsh-s-other:{}", shell.spec.image.as_str()),
        "basis": KIT_VM_BASIS,
    });
    model.with_vm(SHELL, |vm| {
        vm.files.insert(
            "/var/lib/marsh/worker.json".into(),
            serde_json::to_vec(&other).unwrap(),
        )
    });
    assert!(matches!(
        adapter.ensure_shell_vm(&shell.spec),
        Err(SbxError::IncompatibleVm { .. })
    ));
    assert_eq!(model.vm(SHELL).unwrap().id, id);
    assert_eq!(model.count("rm"), 0);
}

/// A half-built shell VM (its preparation was interrupted before the marker
/// was written), one marked by another name and one stock SBX cannot exec in
/// are all refused, and the refusal says `marsh reset` recovers it.
#[test]
fn a_refused_owned_shell_vm_says_how_to_recover() {
    let shell = ShellFixture::new();
    let model = StockModel::new();
    let adapter = model.adapter();
    model.seed_owned(&adapter, SHELL);
    let error = adapter.ensure_shell_vm(&shell.spec).unwrap_err();
    assert_names_reset(&error, "cannot be reused: it has no marsh worker marker; ");

    let other = serde_json::json!({
        "schema": "marsh.worker/v1",
        "profile": format!("shell:marsh-s-other:{}", shell.spec.image.as_str()),
        "basis": KIT_VM_BASIS,
    });
    model.with_vm(SHELL, |vm| {
        vm.files.insert(
            "/var/lib/marsh/worker.json".into(),
            serde_json::to_vec(&other).unwrap(),
        )
    });
    let error = adapter.ensure_shell_vm(&shell.spec).unwrap_err();
    assert_names_reset(&error, "cannot be reused: its worker marker profile is ");

    model.with_vm(SHELL, |vm| {
        vm.files
            .insert("/var/lib/marsh/worker.json".into(), b"junk".to_vec())
    });
    let error = adapter.ensure_shell_vm(&shell.spec).unwrap_err();
    assert_names_reset(
        &error,
        "cannot be reused: its worker marker is not a marsh marker; ",
    );

    let down = ExecDown::adapter(&model);
    model.seed_owned(&down, SHELL);
    let error = down.ensure_shell_vm(&shell.spec).unwrap_err();
    assert!(matches!(error, SbxError::UnreadableVm { .. }), "{error}");
    assert_names_reset(
        &error,
        "could not be read (stock SBX could not start or exec in it): Error: sandbox failed to start: boom; check that `sbx ls` works and try again; if it keeps happening, ",
    );
    assert_eq!(model.count("rm"), 0);
}

/// Review of B-03/B9: `reset_shell_vm` passes a day-long deadline, and its
/// wait for the VM's fence must still end at the fence cap.
#[test]
fn a_shell_reset_with_a_distant_deadline_stops_waiting_for_the_fence() {
    let model = StockModel::new();
    let adapter = Arc::new(
        model
            .adapter()
            .with_preparation_timeouts(PreparationTimeouts {
                fence: Duration::from_millis(100),
                ..PreparationTimeouts::default()
            }),
    );
    let shell = ShellFixture::new();
    let (fence, _cleanup) =
        weak_rw_transition_lock(&adapter.grant_vm_transition_locks, shell.spec.name.clone());
    let _held = fence.read().unwrap();
    let (send, receive) = mpsc::channel();
    {
        let adapter = Arc::clone(&adapter);
        let spec = shell.spec.clone();
        thread::spawn(move || {
            let _ = send.send(adapter.reset_shell_vm(&spec));
        });
    }
    let result = receive.recv_timeout(Duration::from_secs(10));
    assert!(
        matches!(result, Ok(Err(SbxError::ShellMountAdmissionBusy))),
        "{result:?}"
    );
}
