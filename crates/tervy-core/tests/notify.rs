//! Desktop-notification decisions against real supervised processes. Kept
//! out of processes.rs: these run for 10s+ and the parallel load pushed
//! that file's hang guards over.
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use tervy_core::notify::NoticeKind;
use tervy_core::supervisor::{Command, CoreEvent, SessionId, SessionStatus, Supervisor};

fn next(runtime: &Supervisor, deadline: Instant) -> CoreEvent {
    loop {
        if let Ok(event) = runtime.events.try_recv() {
            return event;
        }
        assert!(Instant::now() < deadline, "process supervisor timed out");
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn config(name: &str, program: &str) -> (PathBuf, PathBuf) {
    let folder = std::env::temp_dir().join(format!("tervy-notify-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("worker.py"), program).unwrap();
    let path = folder.join("config.toml");
    std::fs::write(&path, format!("[[projects]]\nid='p'\nname='P'\npath={:?}\n[[projects.processes]]\nid='worker'\nname='Worker'\ncommand=\"/usr/bin/python3 -u worker.py\"\nstop_timeout_secs=1\nrestart={{policy='on-failure',max_retries=5}}\n", folder.to_string_lossy())).unwrap();
    (folder, path)
}
fn configured(runtime: &Supervisor, deadline: Instant) -> SessionId {
    loop {
        if let CoreEvent::SessionChanged(info) = next(runtime, deadline)
            && info.process.as_deref() == Some("worker")
        {
            return info.id;
        }
    }
}
fn shutdown(runtime: &Supervisor, deadline: Instant) {
    runtime.handle.send(Command::Shutdown);
    loop {
        if let CoreEvent::ShutdownComplete { clean } = next(runtime, deadline) {
            assert!(clean);
            break;
        }
    }
}

#[test]
fn crash_and_recovery_notify_once_and_user_stop_is_quiet() {
    let (folder, path) = config(
        "recovery",
        r#"import pathlib,time
p=pathlib.Path('attempts'); n=int(p.read_text())+1 if p.exists() else 1;p.write_text(str(n))
if n<2:raise SystemExit(3)
print('UP',flush=True)
time.sleep(1000)
"#,
    );
    let runtime = Supervisor::start(path, None).unwrap();
    // Recovery is announced only after RECOVERY_WAIT (10s) of uptime.
    let deadline = Instant::now() + Duration::from_secs(30);
    let id = configured(&runtime, deadline);
    runtime.handle.send(Command::Start(id));
    let mut notices = vec![];
    while notices.len() < 2 {
        if let CoreEvent::Notify(notice) = next(&runtime, deadline) {
            assert_eq!(notice.session, id);
            notices.push(notice);
        }
    }
    assert_eq!(
        notices[0].kind,
        NoticeKind::ProcessFailed { retrying: true }
    );
    assert_eq!(notices[0].title, "Worker stopped");
    assert_eq!(notices[0].body, "P · Exited with 3 · restarting");
    assert_eq!(notices[1].kind, NoticeKind::ProcessRecovered);
    runtime.handle.send(Command::Stop(id));
    loop {
        match next(&runtime, deadline) {
            CoreEvent::Notify(notice) => panic!("user stop notified: {notice:?}"),
            CoreEvent::SessionChanged(info)
                if info.id == id && info.status == SessionStatus::Stopped =>
            {
                break;
            }
            _ => {}
        }
    }
    shutdown(&runtime, deadline);
    drop(runtime);
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_process_that_dies_at_every_start_never_reports_recovery() {
    // Up briefly at each start, then dies: well inside RECOVERY_WAIT.
    let (folder, path) = config(
        "bootloop",
        "import time\ntime.sleep(0.5)\nraise SystemExit(4)\n",
    );
    let runtime = Supervisor::start(path, None).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    let id = configured(&runtime, deadline);
    runtime.handle.send(Command::Start(id));
    // Retries spawn ~1s, ~2s and ~4s after each death; each is Running for
    // 0.5s. Watch 12s from the first start (startup itself can be slow).
    let mut notices = vec![];
    let mut starts = 0;
    let mut window = None;
    while window.is_none_or(|end| Instant::now() < end) {
        assert!(Instant::now() < deadline, "process never started");
        match runtime.events.try_recv() {
            Ok(CoreEvent::Notify(notice)) => notices.push(notice.kind),
            Ok(CoreEvent::SessionStarted { info, .. }) if info.id == id => {
                starts += 1;
                window.get_or_insert(Instant::now() + Duration::from_secs(12));
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(starts >= 3, "only {starts} starts");
    assert!(
        !notices.contains(&NoticeKind::ProcessRecovered),
        "{notices:?}"
    );
    // Crash notices inside one minute collapse to the first.
    assert_eq!(notices, [NoticeKind::ProcessFailed { retrying: true }]);
    runtime.handle.send(Command::Stop(id));
    shutdown(&runtime, deadline);
    drop(runtime);
    std::fs::remove_dir_all(folder).unwrap();
}
