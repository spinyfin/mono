use super::*;
use std::process::{Child, Command};

const PATIENT: WaitPolicy = WaitPolicy {
    max_wait: Duration::from_secs(30),
    deadline: None,
};

fn wait_for(path: &Path) {
    let until = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn metadata_lock_holder() {
    let Some(root) = std::env::var_os("SINGLE_FLIGHT_LOCK_TEST") else {
        return;
    };
    let root = Path::new(&root);
    let flight = SingleFlight::new(root, "fetch");
    fs::create_dir_all(&flight.dir).unwrap();
    let _held = flight.lock_meta().unwrap();
    fs::write(root.join("ready"), "").unwrap();
    wait_for(&root.join("release"));
}

fn holder(root: &Path) -> Child {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "recovery_tests::metadata_lock_holder", "--nocapture"])
        .env("SINGLE_FLIGHT_LOCK_TEST", root)
        .spawn()
        .unwrap();
    wait_for(&root.join("ready"));
    child
}

#[test]
fn metadata_lock_obeys_deadline_and_cap_while_holder_is_alive() {
    let temp = tempfile::tempdir().unwrap();
    let mut child = holder(temp.path());
    let flight = SingleFlight::new(temp.path(), "fetch");
    let start = Instant::now();
    assert!(matches!(
        flight.run(
            WaitPolicy {
                deadline: Some(start + Duration::from_millis(80)),
                ..PATIENT
            },
            || Ok::<_, ()>(())
        ),
        Outcome::DeadlineExceeded
    ));
    assert!(matches!(
        flight.run(
            WaitPolicy {
                max_wait: Duration::from_millis(80),
                deadline: None
            },
            || Ok::<_, ()>(7)
        ),
        Outcome::Alone {
            reason: AloneReason::WaitCapReached { .. },
            result: Ok(7)
        }
    ));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(child.try_wait().unwrap().is_none());
    fs::write(temp.path().join("release"), "").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn completed_operation_does_not_wait_to_publish() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "fetch");
    let mut child = None;
    let start = Instant::now();
    let outcome = flight.run(PATIENT, || {
        child = Some(holder(temp.path()));
        Ok::<_, ()>(())
    });
    assert!(matches!(outcome, Outcome::Led(Ok(()))));
    assert!(start.elapsed() < Duration::from_secs(5));
    fs::write(temp.path().join("release"), "").unwrap();
    assert!(child.unwrap().wait().unwrap().success());
}

#[test]
fn transient_metadata_lock_contention_does_not_drop_success_publication() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "fetch");
    let first_started = temp.path().join("first-started");
    let first_gate = temp.path().join("first-gate");
    let second_started = temp.path().join("second-started");
    let second_gate = temp.path().join("second-gate");
    let runs = Arc::new(AtomicUsize::new(0));

    // Caller 0 leads an initial run so callers 1 and 2 queue together for the
    // second run (which covers both of their tickets).
    let caller0 = {
        let (flight, first_started, first_gate, runs) = (
            flight.clone(),
            first_started.clone(),
            first_gate.clone(),
            Arc::clone(&runs),
        );
        std::thread::spawn(move || {
            flight.run(PATIENT, || {
                runs.fetch_add(1, Ordering::SeqCst);
                fs::write(&first_started, "").unwrap();
                wait_for(&first_gate);
                Ok::<_, ()>(())
            })
        })
    };
    wait_for(&first_started);

    let mut callers = Vec::new();
    for _ in 0..2 {
        let (flight, second_started, second_gate, runs) = (
            flight.clone(),
            second_started.clone(),
            second_gate.clone(),
            Arc::clone(&runs),
        );
        callers.push(std::thread::spawn(move || {
            flight.run(PATIENT, || {
                runs.fetch_add(1, Ordering::SeqCst);
                fs::write(&second_started, "").unwrap();
                wait_for(&second_gate);
                Ok::<_, ()>(())
            })
        }));
    }
    let until = Instant::now() + Duration::from_secs(10);
    while flight.requested().unwrap_or(0) < 3 {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }

    // Release caller 0 so one of callers 1..2 becomes the leader of run 2.
    fs::write(&first_gate, "").unwrap();
    assert!(matches!(caller0.join().unwrap(), Outcome::Led(Ok(()))));
    wait_for(&second_started);

    // Hold state.lock transiently (20ms) right as the second leader finishes
    // its operation so record_success hits WouldBlock on its first attempt and
    // must retry to publish `satisfied` to the waiting peer.
    let meta_lock = flight.lock_meta().unwrap();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        drop(meta_lock);
    });
    fs::write(&second_gate, "").unwrap();

    let outcomes: Vec<_> = callers.into_iter().map(|h| h.join().unwrap()).collect();
    releaser.join().unwrap();

    let led = outcomes.iter().filter(|o| matches!(o, Outcome::Led(Ok(())))).count();
    let joined = outcomes.iter().filter(|o| matches!(o, Outcome::Joined { .. })).count();
    assert_eq!(led, 1, "outcomes: {outcomes:?}");
    assert_eq!(joined, 1, "waiter should join published success: {outcomes:?}");
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn old_leader_cannot_publish_into_recovered_metadata() {
    for corrupt in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let flight = SingleFlight::new(temp.path(), "fetch");
        let mut ticket = flight.register().unwrap();
        for _ in 1..100 {
            ticket = flight.register().unwrap();
        }
        // A live leader has captured coverage before metadata disappears.
        let Poll::Lead {
            _leadership,
            covers,
            generation,
        } = flight.poll(&ticket).unwrap()
        else {
            panic!("leader");
        };
        if corrupt {
            fs::write(flight.dir.join("state.json"), "broken").unwrap();
        } else {
            fs::remove_file(flight.dir.join("state.json")).unwrap();
        }
        let replacement = flight.register().unwrap();
        assert!(flight.record_success(covers, &generation).is_err());
        drop(_leadership);
        assert!(matches!(flight.poll(&replacement).unwrap(), Poll::Lead { .. }));
        // A later upstream change must cause another operation, never join.
        let mut upstream = "old";
        assert!(matches!(
            flight.run(PATIENT, || Ok::<_, ()>(upstream)),
            Outcome::Led(Ok("old"))
        ));
        upstream = "new";
        assert!(matches!(
            flight.run(PATIENT, || Ok::<_, ()>(upstream)),
            Outcome::Led(Ok("new"))
        ));
    }
}
