use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use super::{AloneReason, Outcome, SingleFlight, WaitPolicy};

/// Generous enough never to fire in these tests unless a test asks for it.
const PATIENT: WaitPolicy = WaitPolicy {
    max_wait: Duration::from_secs(60),
    deadline: None,
};

const CHILD_ROOT_ENV: &str = "PROCESS_SINGLE_FLIGHT_CHILD_ROOT";
const CHILD_KEY_ENV: &str = "PROCESS_SINGLE_FLIGHT_CHILD_KEY";
const CHILD_RUNS_ENV: &str = "PROCESS_SINGLE_FLIGHT_CHILD_RUNS";
const CHILD_GATE_ENV: &str = "PROCESS_SINGLE_FLIGHT_CHILD_GATE";
const CHILD_OUTCOME_ENV: &str = "PROCESS_SINGLE_FLIGHT_CHILD_OUTCOME";

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < give_up, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn line_count(path: &Path) -> usize {
    fs::read_to_string(path).map(|text| text.lines().count()).unwrap_or(0)
}

fn append_line(path: &Path, line: &str) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn label<T, E>(outcome: &Outcome<T, E>) -> &'static str {
    match outcome {
        Outcome::Led(Ok(_)) => "led",
        Outcome::Led(Err(_)) => "led-failed",
        Outcome::Joined { .. } => "joined",
        Outcome::Alone { .. } => "alone",
        Outcome::DeadlineExceeded => "deadline",
    }
}

/// The body of a caller in a separate process. Without the environment this
/// test sets it returns at once, so running the whole suite never spawns
/// anything from here.
#[test]
fn child_process_caller() {
    let Some(root) = std::env::var_os(CHILD_ROOT_ENV) else {
        return;
    };
    let key = std::env::var(CHILD_KEY_ENV).unwrap();
    let runs = PathBuf::from(std::env::var_os(CHILD_RUNS_ENV).unwrap());
    let gate = PathBuf::from(std::env::var_os(CHILD_GATE_ENV).unwrap());
    let outcome_path = PathBuf::from(std::env::var_os(CHILD_OUTCOME_ENV).unwrap());
    let outcome = SingleFlight::new(Path::new(&root), &key).run(PATIENT, || {
        append_line(&runs, &std::process::id().to_string());
        wait_until("the gate to open", || gate.exists());
        Ok::<(), String>(())
    });
    fs::write(outcome_path, label(&outcome)).unwrap();
}

fn spawn_child(root: &Path, key: &str, runs: &Path, gate: &Path, outcome: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::child_process_caller",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ROOT_ENV, root)
        .env(CHILD_KEY_ENV, key)
        .env(CHILD_RUNS_ENV, runs)
        .env(CHILD_GATE_ENV, gate)
        .env(CHILD_OUTCOME_ENV, outcome)
        .spawn()
        .unwrap()
}

/// Six processes ask for the same refresh. The first is already running when
/// the other five ask, so they cannot reuse its run (it started before they
/// asked): exactly one more run serves all five.
#[test]
fn concurrent_processes_share_one_run_that_started_after_they_asked() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("coordination");
    let runs = temp.path().join("runs");
    let gate = temp.path().join("gate");
    let key = "git fetch";
    let outcome_of = |index: usize| temp.path().join(format!("outcome-{index}"));

    let mut children = vec![spawn_child(&root, key, &runs, &gate, &outcome_of(0))];
    wait_until("the first caller to start its run", || line_count(&runs) == 1);
    for index in 1..6 {
        children.push(spawn_child(&root, key, &runs, &gate, &outcome_of(index)));
    }
    let flight = SingleFlight::new(&root, key);
    wait_until("all six callers to ask", || flight.requested().unwrap_or(0) == 6);
    fs::write(&gate, "open").unwrap();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }

    assert_eq!(
        line_count(&runs),
        2,
        "one run for the first caller, one shared by the other five"
    );
    let mut outcomes: Vec<String> = (0..6)
        .map(|index| fs::read_to_string(outcome_of(index)).unwrap())
        .collect();
    outcomes.sort();
    assert_eq!(outcomes, ["joined", "joined", "joined", "joined", "led", "led"]);
}

#[test]
fn sequential_calls_each_run_because_no_earlier_success_is_reused() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    let runs = AtomicUsize::new(0);
    for _ in 0..3 {
        let outcome = flight.run(PATIENT, || {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok::<(), ()>(())
        });
        assert!(matches!(outcome, Outcome::Led(Ok(()))));
    }
    assert_eq!(runs.load(Ordering::SeqCst), 3);
}

#[test]
fn different_keys_and_roots_do_not_coalesce() {
    let temp = tempfile::tempdir().unwrap();
    let first_root = temp.path().join("store-a");
    let second_root = temp.path().join("store-b");
    let flights = [
        SingleFlight::new(&first_root, "git fetch"),
        SingleFlight::new(&first_root, "git fetch --remote upstream"),
        SingleFlight::new(&second_root, "git fetch"),
    ];
    let all_running = Arc::new(Barrier::new(flights.len()));
    let handles: Vec<_> = flights
        .into_iter()
        .map(|flight| {
            let all_running = Arc::clone(&all_running);
            // Each run waits until every run has started, so this only
            // finishes if none of them waited on another.
            thread::spawn(move || {
                flight.run(PATIENT, || {
                    all_running.wait();
                    Ok::<(), ()>(())
                })
            })
        })
        .collect();
    for handle in handles {
        assert!(matches!(handle.join().unwrap(), Outcome::Led(Ok(()))));
    }
}

/// A failed run is never handed to waiters: one of them runs again, and its
/// success serves the rest.
#[test]
fn waiters_recover_from_a_failed_leader_without_seeing_its_error() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    let gate = temp.path().join("gate");
    let runs = Arc::new(AtomicUsize::new(0));

    let leader = {
        let (flight, runs, gate) = (flight.clone(), Arc::clone(&runs), gate.clone());
        thread::spawn(move || {
            flight.run(PATIENT, || {
                runs.fetch_add(1, Ordering::SeqCst);
                wait_until("the gate to open", || gate.exists());
                Err::<(), &str>("remote hung up")
            })
        })
    };
    wait_until("the leader to start", || runs.load(Ordering::SeqCst) == 1);
    let waiters: Vec<_> = (0..4)
        .map(|_| {
            let (flight, runs) = (flight.clone(), Arc::clone(&runs));
            thread::spawn(move || {
                flight.run(PATIENT, || {
                    runs.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), &str>(())
                })
            })
        })
        .collect();
    wait_until("all callers to ask", || flight.requested().unwrap_or(0) == 5);
    fs::write(&gate, "open").unwrap();

    assert!(matches!(leader.join().unwrap(), Outcome::Led(Err("remote hung up"))));
    let mut outcomes: Vec<&str> = waiters
        .into_iter()
        .map(|waiter| label(&waiter.join().unwrap()))
        .collect();
    outcomes.sort();
    assert_eq!(outcomes, ["joined", "joined", "joined", "led"]);
    assert_eq!(runs.load(Ordering::SeqCst), 2);

    // The recovery left nothing behind: the next caller runs afresh.
    let next = flight.run(PATIENT, || Ok::<(), &str>(()));
    assert!(matches!(next, Outcome::Led(Ok(()))));
}

/// A leader that dies mid-run releases leadership with its file descriptor,
/// and the waiter runs the operation itself.
#[test]
fn a_waiter_takes_over_from_a_leader_that_dies() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    let runs = Arc::new(AtomicUsize::new(0));
    let leader = {
        let (flight, runs) = (flight.clone(), Arc::clone(&runs));
        thread::spawn(move || {
            flight.run(PATIENT, || -> Result<(), ()> {
                runs.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(200));
                panic!("leader interrupted");
            })
        })
    };
    wait_until("the leader to start", || runs.load(Ordering::SeqCst) == 1);
    let waiter = {
        let (flight, runs) = (flight.clone(), Arc::clone(&runs));
        thread::spawn(move || {
            flight.run(PATIENT, || {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<(), ()>(())
            })
        })
    };
    assert!(leader.join().is_err(), "the leader panicked");
    assert!(matches!(waiter.join().unwrap(), Outcome::Led(Ok(()))));
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[test]
fn a_waiter_stops_at_its_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    let gate = temp.path().join("gate");
    let started = Arc::new(AtomicUsize::new(0));
    let leader = {
        let (flight, gate, started) = (flight.clone(), gate.clone(), Arc::clone(&started));
        thread::spawn(move || {
            flight.run(PATIENT, || {
                started.fetch_add(1, Ordering::SeqCst);
                wait_until("the gate to open", || gate.exists());
                Ok::<(), ()>(())
            })
        })
    };
    wait_until("the leader to start", || started.load(Ordering::SeqCst) == 1);
    let policy = WaitPolicy {
        max_wait: Duration::from_secs(60),
        deadline: Some(Instant::now() + Duration::from_millis(100)),
    };
    let outcome = flight.run(policy, || -> Result<(), ()> { panic!("must not run") });
    assert!(matches!(outcome, Outcome::DeadlineExceeded));
    fs::write(&gate, "open").unwrap();
    assert!(matches!(leader.join().unwrap(), Outcome::Led(Ok(()))));
}

#[test]
fn a_waiter_runs_alone_once_a_wedged_leader_outlasts_the_wait_cap() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    let gate = temp.path().join("gate");
    let started = Arc::new(AtomicUsize::new(0));
    let leader = {
        let (flight, gate, started) = (flight.clone(), gate.clone(), Arc::clone(&started));
        thread::spawn(move || {
            flight.run(PATIENT, || {
                started.fetch_add(1, Ordering::SeqCst);
                wait_until("the gate to open", || gate.exists());
                Ok::<(), ()>(())
            })
        })
    };
    wait_until("the leader to start", || started.load(Ordering::SeqCst) == 1);
    let policy = WaitPolicy {
        max_wait: Duration::from_millis(100),
        deadline: None,
    };
    let outcome = flight.run(policy, || Ok::<u8, ()>(7));
    assert!(
        matches!(
            outcome,
            Outcome::Alone {
                reason: AloneReason::WaitCapReached { .. },
                result: Ok(7)
            }
        ),
        "{outcome:?}"
    );
    fs::write(&gate, "open").unwrap();
    assert!(matches!(leader.join().unwrap(), Outcome::Led(Ok(()))));
}

#[test]
fn unusable_coordination_files_fall_back_to_running_alone() {
    let temp = tempfile::tempdir().unwrap();
    let not_a_directory = temp.path().join("file");
    fs::write(&not_a_directory, "").unwrap();
    let outcome = SingleFlight::new(&not_a_directory, "git fetch").run(PATIENT, || Ok::<u8, ()>(3));
    assert!(
        matches!(
            outcome,
            Outcome::Alone {
                reason: AloneReason::Unavailable(_),
                result: Ok(3)
            }
        ),
        "{outcome:?}"
    );
}

#[test]
fn a_corrupt_state_file_costs_a_run_not_a_failure() {
    let temp = tempfile::tempdir().unwrap();
    let flight = SingleFlight::new(temp.path(), "git fetch");
    assert!(matches!(flight.run(PATIENT, || Ok::<(), ()>(())), Outcome::Led(Ok(()))));
    for entry in fs::read_dir(temp.path()).unwrap() {
        fs::write(entry.unwrap().path().join("state.json"), "not json").unwrap();
    }
    assert!(matches!(flight.run(PATIENT, || Ok::<(), ()>(())), Outcome::Led(Ok(()))));
}
