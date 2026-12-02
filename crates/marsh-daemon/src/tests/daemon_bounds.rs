//! Daemon resource bounds, through the real socket: each test drives one
//! path to its bound, then checks that a host request still gets its reply.
use super::*;

/// Argv branches that end at once with status 0; no job runs.
#[derive(Debug)]
struct Instant0;

impl DaemonBackend for Instant0 {
    fn registered_commands(&self) -> Result<Vec<String>, DaemonError> {
        Ok(vec!["fixture".into()])
    }

    fn prepare(
        &self,
        _: &LoadSelection,
        _: &SessionSpec,
        _: PreparationProgress,
        _: DaemonStore,
    ) -> Result<PreparationResult, DaemonError> {
        Ok(PreparationResult::default())
    }

    fn execute(
        &self,
        _: ExecuteSpec,
        attachment: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        attachment.send(&AttachmentFrame::Exited { code: 0 })
    }

    fn open_shell(
        &self,
        _: ShellSpec,
        _: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        Err(DaemonError::InvalidState("no shells here".into()))
    }
}

struct Daemon {
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    server: Arc<Server>,
    stop: Arc<AtomicBool>,
    task: Option<thread::JoinHandle<()>>,
}

impl Daemon {
    fn start(configure: impl FnOnce(Server) -> Server) -> Self {
        let root = home();
        let home = root.path().join("scope");
        let project = root.path().join("project");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        fs::write(project.join("file"), "x\n").unwrap();
        let project = project.canonicalize().unwrap();
        let server = Arc::new(configure(
            Server::bind(&home)
                .unwrap()
                .with_backend(Arc::new(Instant0)),
        ));
        let (stop, task) = start_server(Arc::clone(&server));
        Self {
            _root: root,
            home,
            project,
            server,
            stop,
            task: Some(task),
        }
    }

    fn client(&self) -> Client {
        Client::connect(&self.home).unwrap()
    }

    /// A host request answers within a short budget.
    fn answers(&self) {
        let client = self.client();
        returns("a host status request", move || {
            client.status(None).unwrap()
        });
    }

    /// A host CLI's session, which lasts one split.
    fn session(&self) -> SessionSpec {
        let authority = authority(self.project.to_str().unwrap(), &self.home);
        let session_id = self
            .server
            .store
            .attach_shell(std::process::id(), authority.clone());
        split::session_spec(&session_id, &authority)
    }

    fn spec(&self, branches: usize, session: SessionSpec) -> split::SplitCreateSpec {
        split::SplitCreateSpec {
            session,
            cwd: self.project.clone(),
            branches: (0..branches)
                .map(|index| split::BranchSpec {
                    label: format!("b{index}"),
                    shell: None,
                    argv: Some(vec![b"fixture".to_vec()]),
                })
                .collect(),
            environment: marsh_contracts::ExportedEnvironment::default(),
            start_env: BTreeMap::new(),
            detach: false,
            open: false,
            from: None,
            label: None,
            model: None,
            usage: None,
            spawn: None,
        }
    }

    /// One split of `branches` argv branches, run to its end and joined.
    fn split(&self, branches: usize) {
        let spec = self.spec(branches, self.session());
        let mut stream = self
            .client()
            .open_request(PublicRequest::SplitCreate(spec))
            .unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        write_frame(&mut stream, &AttachmentFrame::StdinEof).unwrap();
        let PublicReply::SplitStarted { id } = read_frame(&mut stream).unwrap() else {
            panic!("split refused")
        };
        let finished = read_frame::<PublicReply>(&mut stream).unwrap();
        assert!(
            matches!(finished, PublicReply::SplitFinished { status: 0, .. }),
            "{finished:?}"
        );
        drop(stream);
        let mut join = self
            .client()
            .open_request(PublicRequest::SplitJoin { split: id })
            .unwrap();
        join.set_read_timeout(Some(PATIENCE)).unwrap();
        let joined = read_frame::<PublicReply>(&mut join).unwrap();
        assert!(
            matches!(joined, PublicReply::SplitJoined { .. }),
            "{joined:?}"
        );
        write_frame(
            &mut join,
            &split::SplitRelease {
                status: 0,
                keep: false,
                consumer: None,
            },
        )
        .unwrap();
        let done = read_frame::<PublicReply>(&mut join).unwrap();
        assert!(matches!(done, PublicReply::SplitDone { .. }), "{done:?}");
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(task) = self.task.take() {
            task.join().unwrap();
        }
    }
}

fn open_descriptors() -> usize {
    fs::read_dir("/dev/fd").unwrap().count()
}

/// A-02: a finished split keeps neither its branches' daemon connections nor
/// its runtime; the descriptor count returns to where it was.
#[test]
fn finished_splits_release_their_branch_connections_and_runtime() {
    let daemon = Daemon::start(|server| server);
    // The first split warms whatever is opened once (journals, threads).
    daemon.split(4);
    wait_until("the first split's runtime is released", || {
        daemon.server.splits.runtimes() == 0
    });
    let baseline = open_descriptors();
    for _ in 0..25 {
        daemon.split(4);
    }
    // 100 branches: a leak of three descriptors each would be 300.
    wait_until("split runtimes are released", || {
        daemon.server.splits.runtimes() == 0
    });
    wait_until("branch descriptors are closed", || {
        open_descriptors() <= baseline + 8
    });
    daemon.answers();
}

/// Argv branches that end at once, except one whose argument is `hold`,
/// which runs until released.
#[derive(Debug)]
struct HoldOne(Arc<AtomicBool>);

impl DaemonBackend for HoldOne {
    fn registered_commands(&self) -> Result<Vec<String>, DaemonError> {
        Ok(vec!["fixture".into()])
    }

    fn prepare(
        &self,
        _: &LoadSelection,
        _: &SessionSpec,
        _: PreparationProgress,
        _: DaemonStore,
    ) -> Result<PreparationResult, DaemonError> {
        Ok(PreparationResult::default())
    }

    fn execute(
        &self,
        request: ExecuteSpec,
        attachment: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        if request.arguments.iter().any(|argument| argument == b"hold") {
            while !self.0.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(10));
            }
        }
        attachment.send(&AttachmentFrame::Exited { code: 0 })
    }

    fn open_shell(
        &self,
        _: ShellSpec,
        _: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        Err(DaemonError::InvalidState("no shells here".into()))
    }
}

/// A-02: a branch's daemon connection goes when the branch ends, while its
/// siblings still run and while the creator still holds its create stream.
#[test]
fn an_ended_branch_releases_its_connection_while_the_split_runs_on() {
    let release = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(HoldOne(Arc::clone(&release)));
    let daemon = Daemon::start(|server| server.with_backend(backend));
    let mut spec = daemon.spec(4, daemon.session());
    spec.branches[0].argv = Some(vec![b"fixture".to_vec(), b"hold".to_vec()]);
    let mut stream = daemon
        .client()
        .open_request(PublicRequest::SplitCreate(spec))
        .unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write_frame(&mut stream, &AttachmentFrame::StdinEof).unwrap();
    let PublicReply::SplitStarted { .. } = read_frame(&mut stream).unwrap() else {
        panic!("split refused")
    };
    wait_until("the three quick branches release their connections", || {
        daemon.server.splits.listed_executions() == 1
    });
    release.store(true, Ordering::Release);
    let finished = read_frame::<PublicReply>(&mut stream).unwrap();
    assert!(
        matches!(finished, PublicReply::SplitFinished { status: 0, .. }),
        "{finished:?}"
    );
    // The create stream is still open, so the runtime stays; its branches'
    // connections do not.
    assert_eq!(daemon.server.splits.runtimes(), 1);
    assert_eq!(daemon.server.splits.listed_executions(), 0);
    daemon.answers();
}

/// A-02: a client that goes away before it reads `SplitStarted` leaves no
/// runtime and no running split behind.
#[test]
fn a_split_whose_client_left_before_it_started_leaves_nothing_running() {
    let daemon = Daemon::start(|server| server);
    let spec = daemon.spec(1, daemon.session());
    let stream = daemon
        .client()
        .open_request(PublicRequest::SplitCreate(spec))
        .unwrap();
    stream.shutdown(std::net::Shutdown::Read).unwrap();
    let mut writer = &stream;
    write_frame(&mut writer, &AttachmentFrame::StdinEof).unwrap();
    drop(stream);
    wait_until("the abandoned split's runtime is released", || {
        daemon.server.splits.runtimes() == 0
    });
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(daemon.server.splits.runtimes(), 0);
    assert_eq!(daemon.server.splits.counts().active, 0);
    daemon.answers();
}

impl Daemon {
    /// A job of a session in the project, and its capability token.
    fn job(&self) -> (String, String) {
        let session = self.session();
        let (job, _) = self
            .server
            .store
            .begin_job(NewJob {
                label: None,
                session_id: session.session_id,
                command: "fixture".into(),
                kit_ref: "fixture".into(),
                workload_image: format!("fixture@sha256:{}", "a".repeat(64)),
                mounts: Vec::new(),
            })
            .unwrap();
        let token = self.server.store.issue_capability_token(&job).unwrap();
        (job, token)
    }

    /// What a job's bridge does for one `cap.sock` channel: take the job's
    /// slot, then connect and send a `SplitCreate` that never sends its
    /// input's end, so the daemon holds the connection.
    fn held_split(
        &self,
        job: &str,
        token: &str,
    ) -> Result<(CapabilityConnection, UnixStream), String> {
        let slot = self.server.store.capability_connection(job)?;
        let mut stream = UnixStream::connect(&self.client().paths.socket).unwrap();
        write_frame(
            &mut stream,
            &Envelope {
                protocol: PROTOCOL.into(),
                token: token.to_owned(),
                body: PublicRequest::SplitCreate(self.spec(1, self.session())),
            },
        )
        .unwrap();
        write_frame(
            &mut stream,
            &AttachmentFrame::Stdin {
                bytes: b"input".to_vec(),
            },
        )
        .unwrap();
        Ok((slot, stream))
    }
}

/// `bytes` zero bytes of split input, in frames the daemon accepts, until
/// it stops reading (a refusal).
fn input(stream: &mut UnixStream, bytes: usize) {
    for chunk in vec![0_u8; bytes].chunks(SHELL_STDIN_CHUNK) {
        let frame = AttachmentFrame::Stdin {
            bytes: chunk.to_vec(),
        };
        if write_frame(stream, &frame).is_err() {
            return;
        }
    }
}

/// No reply yet: the daemon is still holding `stream` open.
fn held(stream: &UnixStream) -> bool {
    let mut stream = stream;
    if stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .is_err()
    {
        return false;
    }
    matches!(
        stream.read(&mut [0; 1]),
        Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
    )
}

/// A-03: one job holds at most twice `job-children`, plus 4, daemon
/// connections, jobs together at most three quarters of the cap, and the
/// host's quarter is left: a status and a jobs request still get through.
#[test]
fn jobs_never_take_the_hosts_share_of_daemon_connections() {
    let daemon = Daemon::start(|server| server.with_connection_cap(64));
    let per_job = connection_budget::per_job(daemon.server.store.job_limits().job_children);
    let share = connection_budget::capability_share(64);
    assert_eq!((per_job, share), (36, 48));
    let (first, first_token) = daemon.job();
    let mut holding = (0..per_job)
        .map(|_| daemon.held_split(&first, &first_token).unwrap())
        .collect::<Vec<_>>();
    assert!(
        held(&holding[0].1),
        "the daemon must hold the split's create"
    );
    let refused = daemon.held_split(&first, &first_token).unwrap_err();
    assert!(refused.contains("at most 36 at once"), "{refused}");
    // Other jobs fill the rest of the jobs' share, and no more.
    let refused = 'fill: loop {
        let (job, token) = daemon.job();
        for _ in 0..per_job {
            match daemon.held_split(&job, &token) {
                Ok(more) => holding.push(more),
                Err(message) => break 'fill message,
            }
        }
    };
    assert!(
        refused.contains("jobs hold 48 daemon connections"),
        "{refused}"
    );
    wait_until("the daemon holds every job connection", || {
        holding.iter().all(|(_, stream)| held(stream))
    });
    assert_eq!(holding.len(), share);
    // The host still gets through: a status and a jobs request.
    daemon.answers();
    let client = daemon.client();
    let jobs = returns("a host jobs request", move || {
        client.request(PublicRequest::Jobs).unwrap()
    });
    assert!(matches!(jobs, PublicReply::Jobs(_)), "{jobs:?}");
    // A connection that ends frees its job's slot.
    drop(holding.pop());
    let (job, token) = daemon.job();
    daemon.held_split(&job, &token).unwrap();
    drop(holding);
    wait_until("every slot is released", || {
        daemon.server.store.lock().connections.held_total() == 0
    });
}

/// A child the daemon runs for a job's `ProcessRun`, held until released:
/// what a job's bridge does for one `cap.sock` channel, then the request.
fn held_run(
    daemon: &Daemon,
    job: &str,
    token: &str,
) -> Result<(CapabilityConnection, UnixStream), String> {
    let slot = daemon.server.store.capability_connection(job)?;
    let mut stream = UnixStream::connect(&daemon.client().paths.socket).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    let session = daemon.server.store.job(job).unwrap().session_id;
    let authority = authority(daemon.project.to_str().unwrap(), &daemon.home);
    let spec = ExecuteSpec {
        model: None,
        usage: None,
        label: None,
        kit: None,
        acp: false,
        working_directory: None,
        command: "fixture".into(),
        arguments: vec![b"hold".to_vec()],
        placement: Placement::Local,
        environment: BTreeMap::new(),
        session: split::session_spec(&session, &authority),
        process: None,
    };
    write_frame(
        &mut stream,
        &Envelope {
            protocol: PROTOCOL.into(),
            token: token.to_owned(),
            body: PublicRequest::ProcessRun(spec),
        },
    )
    .unwrap();
    match read_frame::<PublicReply>(&mut stream) {
        Ok(PublicReply::ExecutionAccepted) => Ok((slot, stream)),
        other => Err(format!("{other:?}")),
    }
}

/// A-03: the daemon's own connection that starts a job's `ProcessRun` child
/// takes one of the job's slots, so children within the jobs' share never
/// fill the host's quarter (each child costs two of the 48 slots here).
#[test]
fn process_runs_within_the_jobs_share_leave_the_host_its_quarter() {
    let release = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(HoldOne(Arc::clone(&release)));
    let daemon = Daemon::start(|server| server.with_connection_cap(64).with_backend(backend));
    let mut holding = Vec::new();
    let refused = 'fill: loop {
        let (job, token) = daemon.job();
        for _ in 0..16 {
            match held_run(&daemon, &job, &token) {
                Ok(run) => holding.push(run),
                Err(message) => break 'fill message,
            }
        }
    };
    assert!(
        refused.contains("jobs hold 48 daemon connections"),
        "{refused}"
    );
    assert_eq!(holding.len(), 24);
    assert_eq!(daemon.server.store.lock().connections.held_total(), 48);
    daemon.answers();
    release.store(true, Ordering::Release);
    drop(holding);
    wait_until("every slot is released", || {
        daemon.server.store.lock().connections.held_total() == 0
    });
}

/// A-03: each argv branch of a job's split is a daemon connection on the
/// job's behalf and takes one of its slots; branches past the jobs' share
/// are refused, and the host is still served.
#[test]
fn a_jobs_split_branches_take_the_jobs_slots() {
    let release = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(HoldOne(Arc::clone(&release)));
    let daemon = Daemon::start(|server| server.with_connection_cap(16).with_backend(backend));
    let (job, token) = daemon.job();
    let slot = daemon.server.store.capability_connection(&job).unwrap();
    let mut spec = daemon.spec(16, daemon.session());
    for branch in &mut spec.branches {
        branch.argv = Some(vec![b"fixture".to_vec(), b"hold".to_vec()]);
    }
    let mut stream = UnixStream::connect(&daemon.client().paths.socket).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write_frame(
        &mut stream,
        &Envelope {
            protocol: PROTOCOL.into(),
            token,
            body: PublicRequest::SplitCreate(spec),
        },
    )
    .unwrap();
    write_frame(&mut stream, &AttachmentFrame::StdinEof).unwrap();
    let started = read_frame::<PublicReply>(&mut stream).unwrap();
    assert!(
        matches!(started, PublicReply::SplitStarted { .. }),
        "{started:?}"
    );
    wait_until("the jobs' share is held", || {
        daemon.server.store.lock().connections.held_total() == 12
    });
    daemon.answers();
    release.store(true, Ordering::Release);
    let finished = read_frame::<PublicReply>(&mut stream).unwrap();
    assert!(
        matches!(finished, PublicReply::SplitFinished { .. }),
        "{finished:?}"
    );
    drop((slot, stream));
    wait_until("every slot is released", || {
        daemon.server.store.lock().connections.held_total() == 0
    });
}

/// Take slots for distinct jobs (each up to its per-job limit) until the
/// jobs' share refuses; how many were taken.
fn fill_jobs_share(daemon: &Daemon) -> (Vec<CapabilityConnection>, String) {
    let mut slots = Vec::new();
    loop {
        let (job, _) = daemon.job();
        loop {
            match daemon.server.store.capability_connection(&job) {
                Ok(slot) => slots.push(slot),
                Err(message) if message.starts_with("marsh: jobs hold") => {
                    return (slots, message);
                }
                Err(_) => break,
            }
        }
    }
}

fn set_daemon_jobs(daemon: &Daemon, daemon_jobs: usize) {
    daemon.server.store.lock().job_defaults = Some(crate::JobDefaults {
        daemon_jobs,
        ..crate::JobDefaults::default()
    });
}

/// A-03: the connection cap grows with `daemon-jobs`, so a full pool of
/// nested children (two connections each) fits in the jobs' share, and the
/// host keeps its quarter: 1024 (share 768) at the default 64, 1371 (share
/// 1029, room for 510 children) at the most, 512.
#[test]
fn the_connection_cap_grows_with_the_job_pool() {
    assert_eq!(connection_budget::connection_cap_for(64), 1024);
    assert_eq!(connection_budget::connection_cap_for(512), 1371);
    let daemon = Daemon::start(|server| server);
    assert_eq!(daemon.server.store.connection_cap(), 1024);
    let (slots, refused) = fill_jobs_share(&daemon);
    assert_eq!(slots.len(), 768, "{refused}");
    drop(slots);
    set_daemon_jobs(&daemon, 512);
    assert_eq!(daemon.server.store.connection_cap(), 1371);
    let (slots, refused) = fill_jobs_share(&daemon);
    assert_eq!(slots.len(), 1029, "{refused}");
    assert!(slots.len() >= 2 * 510);
    drop(slots);
    daemon.answers();
}

/// A-03: the accept loop serves the grown cap, not 1024: at `daemon-jobs`
/// 512, with 1100 idle connections held, a host request (accepted after
/// them) is still served.
#[test]
fn the_accept_loop_serves_past_1024_connections_for_a_large_pool() {
    let daemon = Daemon::start(|server| server);
    set_daemon_jobs(&daemon, 512);
    let socket = daemon.client().paths.socket;
    let deadline = std::time::Instant::now() + PATIENCE;
    let idle = (0..1100)
        .map(|_| {
            loop {
                // Past the listen backlog a connect is refused until the accept
                // loop catches up.
                match UnixStream::connect(&socket) {
                    Ok(stream) => break stream,
                    Err(error)
                        if error.kind() == io::ErrorKind::ConnectionRefused
                            && std::time::Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        })
        .collect::<Vec<_>>();
    wait_until("every idle connection is accepted", || {
        daemon.server.open_connections().load(Ordering::Acquire) >= idle.len()
    });
    daemon.answers();
    // Each was still held (not timed out) while the host was served.
    for stream in &idle {
        stream.set_nonblocking(true).unwrap();
        let read = (&*stream).read(&mut [0; 1]);
        assert!(
            matches!(&read, Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "{read:?}"
        );
    }
}

/// A-03: at `daemon-jobs` 512, more `ProcessRun` children run at once than
/// a fixed 1024 cap allowed (384), and the host is still served.
#[test]
fn a_large_job_pool_runs_its_children_and_the_host_is_served() {
    let release = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(HoldOne(Arc::clone(&release)));
    let daemon = Daemon::start(|server| server.with_backend(backend));
    set_daemon_jobs(&daemon, 512);
    let mut holding = Vec::new();
    while holding.len() < 400 {
        let (job, token) = daemon.job();
        for _ in 0..16 {
            holding.push(held_run(&daemon, &job, &token).unwrap());
        }
    }
    assert!(daemon.server.store.lock().connections.held_total() >= 800);
    daemon.answers();
    release.store(true, Ordering::Release);
    drop(holding);
    wait_until("every slot is released", || {
        daemon.server.store.lock().connections.held_total() == 0
    });
}

/// A-03: past the connection cap a new connection gets a reply saying so,
/// and once the holders go the host is served again.
#[test]
fn a_connection_past_the_cap_is_told_why_and_the_daemon_serves_on() {
    let daemon = Daemon::start(|server| server.with_connection_cap(16));
    // Connections that never send a request hold a slot until the
    // handshake deadline.
    let idle = (0..16)
        .map(|_| UnixStream::connect(&daemon.client().paths.socket).unwrap())
        .collect::<Vec<_>>();
    wait_until("the daemon holds every idle connection", || {
        idle.iter().all(held)
    });
    let mut over = UnixStream::connect(&daemon.client().paths.socket).unwrap();
    over.set_read_timeout(Some(PATIENCE)).unwrap();
    let reply = read_frame::<PublicReply>(&mut over).unwrap();
    assert!(
        matches!(&reply, PublicReply::Error { message, .. } if message.contains("serving 16 connections")),
        "{reply:?}"
    );
    drop(idle);
    wait_until("the host is served again", || {
        daemon.client().status(None).is_ok()
    });
}

/// A refusal a create's stream reads after its input was sent.
fn refusal(stream: &mut UnixStream) -> String {
    // macOS refuses the option (EINVAL) once the peer closed.
    let _ = stream.set_read_timeout(Some(PATIENCE));
    match read_frame::<PublicReply>(stream) {
        Ok(PublicReply::Error { message, .. }) => message,
        other => panic!("{other:?}"),
    }
}

/// A host split that spools `bytes` of input and holds there.
fn host_spooling(daemon: &Daemon, bytes: usize) -> UnixStream {
    let mut stream = daemon
        .client()
        .open_request(PublicRequest::SplitCreate(daemon.spec(1, daemon.session())))
        .unwrap();
    input(&mut stream, bytes);
    stream
}

/// A-03: the input splits hold is bounded per job, for all jobs, and for
/// the host and sessions apart: a job cannot refuse the host's splits, a
/// refusal names the limit that refused, and the daemon still answers.
#[test]
fn split_input_is_bounded_per_job_for_all_jobs_and_for_the_host_apart() {
    let daemon = Daemon::start(|server| server);
    daemon
        .server
        .splits
        .set_spool_limits(4 << 20, 2 << 20, 1 << 20);
    let (job, token) = daemon.job();
    let (_slot, mut first) = daemon.held_split(&job, &token).unwrap();
    input(&mut first, 900 << 10);
    assert!(held(&first));
    let (_slot, mut more) = daemon.held_split(&job, &token).unwrap();
    input(&mut more, 200 << 10);
    let refused = refusal(&mut more);
    assert_eq!(
        refused,
        "split: this job's splits hold 1 MiB of input, the most; try again when one ends"
    );
    // Other jobs fill the jobs' pool.
    let (other, other_token) = daemon.job();
    let (_slot, mut second) = daemon.held_split(&other, &other_token).unwrap();
    input(&mut second, 900 << 10);
    assert!(held(&second));
    let (third, third_token) = daemon.job();
    let (_slot, mut over) = daemon.held_split(&third, &third_token).unwrap();
    input(&mut over, 300 << 10);
    assert_eq!(
        refusal(&mut over),
        "split: jobs' splits hold 2 MiB of input, the most; try again when one ends"
    );
    // The host's splits have their own pool.
    let host = host_spooling(&daemon, 3 << 20);
    assert!(held(&host));
    let mut host_over = host_spooling(&daemon, 2 << 20);
    assert_eq!(
        refusal(&mut host_over),
        "split: the host's and sessions' splits hold 4 MiB of input, the most; try again when one ends"
    );
    daemon.answers();
    // A create's input is released when it ends.
    drop(first);
    let (_slot, mut again) = daemon.held_split(&job, &token).unwrap();
    input(&mut again, 900 << 10);
    wait_until("the first split's input is released", || held(&again));
}

/// A-03: the connection cap leaves descriptors for every connection at its
/// most, at each soft limit `raise_descriptor_limit` may settle on.
#[test]
fn the_connection_cap_fits_the_descriptor_limit() {
    assert_eq!(descriptor_cap(None), usize::MAX);
    for limit in [1024, 4096, 8192, 10_240, 16_384, 1 << 20] {
        let cap = descriptor_cap(Some(limit));
        assert!(
            cap as u64 * DESCRIPTORS_PER_CONNECTION + DESCRIPTOR_HEADROOM <= limit,
            "{limit}: {cap}"
        );
    }
    // At 16384 descriptors the largest job pool gets its whole cap.
    assert!(descriptor_cap(Some(16_384)) >= connection_budget::connection_cap_for(512));
}

/// A-03: binding sizes the job budget from the descriptor limit it settled
/// on, so the jobs' share is three quarters of the cap the accept loop
/// actually keeps.
#[test]
fn bind_sizes_the_job_budget_to_the_real_cap() {
    let daemon = Daemon::start(|server| server);
    let soft = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    let afforded = descriptor_cap(soft);
    let store = &daemon.server.store;
    assert_eq!(store.lock().connections.limit(), afforded);
    assert_eq!(
        store.connection_cap(),
        connection_budget::connection_cap_for(64).min(afforded)
    );
}

/// A-02/A-03: with no descriptor free, `accept` fails (EMFILE). The daemon
/// waits and serves on once descriptors are free again.
#[test]
fn the_daemon_serves_on_after_running_out_of_descriptors() {
    use std::{fmt::Write as _, io::Write as _};
    let daemon = Daemon::start(|server| server);
    let client = daemon.client();
    let mut request = Vec::new();
    write_frame(
        &mut request,
        &Envelope {
            protocol: PROTOCOL.into(),
            token: client.token.clone(),
            body: PublicRequest::Ping,
        },
    )
    .unwrap();
    // A caller in another process (this one will have no descriptor to
    // connect with): it connects when told, then prints the reply's length.
    let script = "import socket, sys\n\
        sys.stdin.readline()\n\
        s = socket.socket(socket.AF_UNIX)\n\
        s.settimeout(60)\n\
        s.connect(sys.argv[1])\n\
        s.sendall(bytes.fromhex(sys.argv[2]))\n\
        try:\n    print(len(s.recv(4)))\n\
        except OSError:\n    print(0)\n";
    let mut caller = fenced(|| {
        Command::new("python3")
            .args(["-c", script])
            .arg(&client.paths.socket)
            .arg(request.iter().fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            }))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    });
    let mut go = caller.stdin.take().unwrap();
    let nofile = rustix::process::Resource::Nofile;
    let limit = rustix::process::getrlimit(nofile);
    let lowest_free = {
        let probe = fs::File::open("/dev/null").unwrap();
        u64::try_from(std::os::fd::AsRawFd::as_raw_fd(&probe)).unwrap()
    };
    rustix::process::setrlimit(
        nofile,
        rustix::process::Rlimit {
            current: Some(lowest_free),
            maximum: limit.maximum,
        },
    )
    .unwrap();
    go.write_all(b"go\n").unwrap();
    // The connection waits in the backlog while every accept fails.
    thread::sleep(Duration::from_millis(500));
    let starved = daemon.task.as_ref().unwrap().is_finished();
    rustix::process::setrlimit(nofile, limit).unwrap();
    assert!(!starved, "the daemon stopped serving at EMFILE");
    // Linux leaves the connection queued, so it is answered now; macOS
    // drops a connection whose accept failed, and the caller sees it close.
    let output = fenced(|| caller.wait_with_output()).unwrap();
    assert!(output.status.success(), "{output:?}");
    let replied = String::from_utf8_lossy(&output.stdout);
    assert!(matches!(replied.trim(), "4" | "0"), "{replied}");
    daemon.answers();
    assert!(!daemon.task.as_ref().unwrap().is_finished());
}

/// Start a job's split of `branches` argv branches that hold until
/// released; its create stream.
fn held_split(daemon: &Daemon, token: &str, branches: usize) -> UnixStream {
    let mut spec = daemon.spec(branches, daemon.session());
    for branch in &mut spec.branches {
        branch.argv = Some(vec![b"fixture".to_vec(), b"hold".to_vec()]);
    }
    let mut stream = UnixStream::connect(&daemon.client().paths.socket).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write_frame(
        &mut stream,
        &Envelope {
            protocol: PROTOCOL.into(),
            token: token.to_owned(),
            body: PublicRequest::SplitCreate(spec),
        },
    )
    .unwrap();
    write_frame(&mut stream, &AttachmentFrame::StdinEof).unwrap();
    let started = read_frame::<PublicReply>(&mut stream).unwrap();
    assert!(
        matches!(started, PublicReply::SplitStarted { .. }),
        "{started:?}"
    );
    stream
}

/// Descriptors open once the count stops changing.
fn settled_descriptors() -> usize {
    let mut last = open_descriptors();
    loop {
        thread::sleep(Duration::from_millis(200));
        let now = open_descriptors();
        if now == last {
            return now;
        }
        last = now;
    }
}

/// A-03: the cap's sizing of [`DESCRIPTORS_PER_CONNECTION`] per connection
/// holds for the costliest connection, a split branch: the daemon's own
/// `Execute` and the branch's output directory. Counted in this process,
/// where the daemon runs, a split of ten held branches holds no more than
/// that per extra branch than a split of two (which cancels each split's
/// own descriptors).
#[test]
fn a_connection_holds_no_more_descriptors_than_the_cap_allows_for() {
    let release = Arc::new(AtomicBool::new(false));
    let backend = Arc::new(HoldOne(Arc::clone(&release)));
    let daemon = Daemon::start(|server| server.with_backend(backend));
    let (_job, token) = daemon.job();
    // Warms whatever a first split opens once.
    daemon.split(1);
    let held = |count| daemon.server.store.lock().connections.held_total() == count;
    let start = settled_descriptors();
    let small = held_split(&daemon, &token, 2);
    wait_until("two branches run", || held(2));
    let two = settled_descriptors() - start;
    let large = held_split(&daemon, &token, 10);
    wait_until("ten more branches run", || held(12));
    let ten = settled_descriptors() - start - two;
    let per_branch = (ten - two).div_ceil(8);
    assert!(
        per_branch as u64 <= DESCRIPTORS_PER_CONNECTION,
        "{per_branch} descriptors per branch connection"
    );
    release.store(true, Ordering::Release);
    drop((small, large));
}

/// Argv branches that each create `0` empty files in their fork, then end.
#[derive(Debug)]
struct Filler(usize);

impl DaemonBackend for Filler {
    fn registered_commands(&self) -> Result<Vec<String>, DaemonError> {
        Ok(vec!["fixture".into()])
    }

    fn prepare(
        &self,
        _: &LoadSelection,
        _: &SessionSpec,
        _: PreparationProgress,
        _: DaemonStore,
    ) -> Result<PreparationResult, DaemonError> {
        Ok(PreparationResult::default())
    }

    fn execute(
        &self,
        request: ExecuteSpec,
        attachment: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        let fork = request.working_directory.unwrap();
        for index in 0..self.0 {
            fs::write(fork.join(format!("empty-{index}")), "")?;
        }
        attachment.send(&AttachmentFrame::Exited { code: 0 })
    }

    fn open_shell(
        &self,
        _: ShellSpec,
        _: ServerAttachment,
        _: DaemonStore,
    ) -> Result<(), DaemonError> {
        Err(DaemonError::InvalidState("no shells here".into()))
    }
}

/// A-06: a branch that makes more empty files than a capture may record
/// fails its capture (the bound is lowered here from 100 000); the split
/// ends and the daemon still answers.
#[test]
fn a_branch_past_the_change_bound_fails_its_capture_and_the_daemon_serves_on() {
    split_fs::TEST_CHANGE_LIMIT.store(50, Ordering::Release);
    let daemon = Daemon::start(|server| server.with_backend(Arc::new(Filler(51))));
    let mut stream = daemon
        .client()
        .open_request(PublicRequest::SplitCreate(daemon.spec(1, daemon.session())))
        .unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    write_frame(&mut stream, &AttachmentFrame::StdinEof).unwrap();
    let PublicReply::SplitStarted { id } = read_frame(&mut stream).unwrap() else {
        panic!("split refused")
    };
    let finished = read_frame::<PublicReply>(&mut stream).unwrap();
    assert!(
        matches!(finished, PublicReply::SplitFinished { status, .. } if status != 0),
        "{finished:?}"
    );
    let shown = daemon.server.splits.record(&id).unwrap();
    let status = shown.branches[0].status.clone().unwrap_or_default();
    assert!(
        status.contains(
            "capture limit: the branch added more than 50 paths; have the branch change fewer files"
        ),
        "{status}"
    );
    daemon.answers();
}

/// A-09: detached sessions (one per host split, per shell branch) are not
/// kept forever: past the newest 256, those no receipt names are forgotten
/// with their project identity and home backing. The daemon still answers.
#[test]
fn detached_sessions_are_forgotten_past_the_newest() {
    let daemon = Daemon::start(|server| server);
    let store = &daemon.server.store;
    let (job, _) = daemon.job();
    let with_job = store.job(&job).unwrap().session_id;
    store.detach_shell(&with_job).unwrap();
    for _ in 0..400 {
        let session = daemon.session();
        store.detach_shell(&session.session_id).unwrap();
    }
    {
        let state = store.lock();
        assert!(state.shells.len() <= 257, "{}", state.shells.len());
        assert!(state.session_home_backings.len() <= 257);
        assert!(state.session_project_identities.len() <= 257);
        assert!(state.detached_sessions.len() <= 257);
        assert!(
            state.shells.contains_key(&with_job),
            "a session a receipt names is kept"
        );
    }
    daemon.answers();
}

/// A-09: a session detached twice (the daemon's split guard, then the host
/// CLI's own detach) counts once: the newest 256 distinct sessions are all
/// kept, and a receipt-named session detached again and again is listed
/// once.
#[test]
fn a_repeated_detach_counts_once() {
    let daemon = Daemon::start(|server| server);
    let store = &daemon.server.store;
    let (job, _) = daemon.job();
    let pinned = store.job(&job).unwrap().session_id;
    for _ in 0..600 {
        store.detach_shell(&pinned).unwrap();
    }
    let sessions = (0..256)
        .map(|_| daemon.session().session_id)
        .collect::<Vec<_>>();
    for session in &sessions {
        store.detach_shell(session).unwrap();
        store.detach_shell(session).unwrap();
    }
    let state = store.lock();
    assert!(
        sessions
            .iter()
            .all(|session| state.shells.contains_key(session)),
        "a double detach halved what is kept"
    );
    assert!(state.shells.contains_key(&pinned));
    assert!(
        state.detached_sessions.len() <= 257,
        "{}",
        state.detached_sessions.len()
    );
}

/// A-09: sessions detached by a verified shell-VM recovery are forgotten
/// past the newest too.
#[test]
fn sessions_a_shell_vm_recovery_detaches_are_forgotten_past_the_newest() {
    let daemon = Daemon::start(|server| server);
    let store = &daemon.server.store;
    for _ in 0..300 {
        let session = daemon.session().session_id;
        store
            .bind_shell_cleanup_vm(&session, "marsh-s-recovered")
            .unwrap();
        store.lock().shells.get_mut(&session).unwrap().state = ShellState::CleanupUncertain;
    }
    store
        .complete_shell_vm_recovery("marsh-s-recovered")
        .unwrap();
    let state = store.lock();
    assert!(state.shells.len() <= 256, "{}", state.shells.len());
    assert!(state.session_home_backings.len() <= 256);
    assert!(state.session_project_identities.len() <= 256);
}
