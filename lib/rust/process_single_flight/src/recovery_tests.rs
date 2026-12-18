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
