// macOS cannot create the shared queues.
#![cfg(target_os = "linux")]

mod support;

use {
    agave_scheduler_handshake::server::Server,
    solana_scheduler::shm::Session,
    support::{FakeAgave, Transfer, Verdict},
};

/// Enough to run out of the fake's shared memory if any kind of allocation is not freed.
const ROUNDS: u64 = 30_000;

#[test]
fn a_full_round_trip_frees_everything() {
    let (mut agave, mut session) = FakeAgave::start(1);
    let mut number = 0;
    for _ in 0..ROUNDS {
        let mut ids = Vec::new();
        for _ in 0..10 {
            number += 1;
            let looked_up = number % 2 == 0;
            let transfer = Transfer {
                looked_up,
                ..Transfer::new(number, 1, 2)
            };
            agave.send(transfer, false);
            let incoming = session.next_transaction().unwrap();
            assert_eq!(session.bytes(incoming.id), transfer.bytes());
            ids.push(incoming.id);
        }

        assert!(session.send_check(&ids));
        agave.answer_checks(|_, _| {});
        let checked = session.next_checked().unwrap().unwrap();
        assert_eq!(checked.iter().map(|c| c.id).collect::<Vec<_>>(), ids);
        assert!(checked[0].looked_up.is_empty());
        assert_eq!(checked[1].looked_up, [[60; 32]]);

        assert!(session.send_execute(0, &ids, 1));
        agave.collect_work();
        agave.run_next(0, |_| Verdict::LANDED);
        let executed = session.next_executed(0).unwrap().unwrap();
        assert!(executed.iter().all(|e| e.response.is_some()));

        assert!(session.send_execute(0, &ids, 1));
        agave.collect_work();
        agave.skip_next(0);
        let executed = session.next_executed(0).unwrap().unwrap();
        assert!(executed.iter().all(|e| e.response.is_none()));

        for id in ids {
            session.free(id);
        }
    }
    assert_eq!(session.held(), 0);
}

#[test]
#[should_panic(expected = "still using")]
fn refuses_to_free_what_agave_is_using() {
    let (mut agave, mut session) = FakeAgave::start(1);
    agave.send(Transfer::new(1, 1, 2), false);
    let id = session.next_transaction().unwrap().id;
    assert!(session.send_check(&[id]));
    session.free(id);
}

#[test]
fn stops_sending_before_agave_queues_can_overflow() {
    let (mut agave, mut session) = FakeAgave::start(1);
    let mut sent = 0;
    for number in 0..2000 {
        agave.send(Transfer::new(number, 1, 2), false);
        let id = session.next_transaction().unwrap().id;
        sent += u64::from(session.send_check(&[id]));
    }
    assert_eq!(sent, 256);
    assert_eq!(agave.answer_checks(|_, _| {}).len(), 256);
}

/// Uses the same server code as the validator, over a real socket.
#[test]
fn connects_to_agaves_own_handshake_server() {
    let path = std::env::temp_dir().join(format!("scheduler-test-{}.ipc", std::process::id()));
    let mut server = Server::new(&path).unwrap();
    let accepting = std::thread::spawn(move || server.accept().map(|agave| agave.workers.len()));
    let session = Session::connect(&path, 3);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(accepting.join().unwrap().unwrap(), 3);
    assert_eq!(session.unwrap().workers(), 3);
}
