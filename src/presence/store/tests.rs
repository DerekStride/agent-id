use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeDelta, Utc};
use tempfile::TempDir;

use crate::{
    activity::ActivityStateValue,
    presence::{
        protocol::{
            Address, ClosePresenceRequest, DiscoverRequest, LookupSelector, OpenPresenceRequest,
            RegisterRequest, SummaryUpdate, UpdatePresenceRequest,
        },
        store::{PresenceStore, StoreError},
    },
};

struct Fixture {
    _dir: TempDir,
    now: Arc<Mutex<DateTime<Utc>>>,
    store: PresenceStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let now = Arc::new(Mutex::new(Utc::now()));
        let clock = now.clone();
        let store = PresenceStore::with_clock(dir.path().join("presence.sqlite3"), move || {
            *clock.lock().unwrap()
        })
        .unwrap();
        Self {
            _dir: dir,
            now,
            store,
        }
    }

    fn address(&self, machine: &str, session_file: &str) -> Address {
        self.store
            .register(
                &RegisterRequest {
                    session_file: session_file.to_owned(),
                    harness_id: Some("session-123".into()),
                    realm: Some("Earth".into()),
                    family: Some("Mallet".into()),
                },
                machine,
            )
            .unwrap()
            .address
    }

    fn open(
        &self,
        address: Address,
        attempt: &str,
        expected_generation: u64,
    ) -> OpenPresenceRequest {
        OpenPresenceRequest {
            address,
            activation_id: format!("activation-{attempt}"),
            expected_generation,
            client_attempt_id: attempt.to_owned(),
            activity: ActivityStateValue::Working,
            observed_at: None,
            location: None,
        }
    }
}

#[test]
fn register_is_idempotent_and_alias_lookup_is_offline_safe() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/same.json");
    let first = f
        .store
        .lookup(&LookupSelector::Address(address.clone()))
        .unwrap()
        .assignment;
    let again = f
        .store
        .register(
            &RegisterRequest {
                session_file: address.session_file.clone(),
                harness_id: None,
                realm: Some("other".into()),
                family: None,
            },
            &address.machine,
        )
        .unwrap();
    assert_eq!(first.name, again.name);
    assert_eq!(first.slug, again.slug);
    assert_eq!(first.created_at, again.created_at);
    assert_eq!(first.updated_at, again.updated_at);
    let by_alias = f
        .store
        .lookup(&LookupSelector::Alias {
            alias: first.slug.clone(),
        })
        .unwrap();
    assert_eq!(by_alias.assignment.address, address);
    assert_eq!(by_alias.presence, None);
}

#[test]
fn longest_registration_components_still_produce_lookup_aliases() {
    let f = Fixture::new();
    let assignment = f
        .store
        .register(
            &RegisterRequest {
                session_file: "/sessions/long-alias.json".into(),
                harness_id: None,
                realm: Some("a".repeat(128)),
                family: Some("b".repeat(128)),
            },
            "laptop-a",
        )
        .unwrap();
    for alias in [assignment.name, assignment.slug] {
        assert_eq!(
            f.store
                .lookup(&LookupSelector::Alias { alias })
                .unwrap()
                .assignment
                .address,
            assignment.address
        );
    }
}

#[test]
fn equal_session_paths_on_distinct_machines_get_distinct_identities() {
    let f = Fixture::new();
    let left = f.address("laptop-a", "/sessions/same.json");
    let right = f.address("workstation-b", "/sessions/same.json");
    let left = f
        .store
        .lookup(&LookupSelector::Address(left))
        .unwrap()
        .assignment;
    let right = f
        .store
        .lookup(&LookupSelector::Address(right))
        .unwrap()
        .assignment;
    assert_ne!(left.slug, right.slug);
    assert_ne!(left.name, right.name);
}

#[test]
fn generation_cas_and_attempt_retries_cannot_replace_newer_leases() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    let opened = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    assert_eq!(opened.generation, 1);
    assert_eq!(
        f.store
            .open_presence(&f.open(address.clone(), "attempt-a", 0))
            .unwrap(),
        opened
    );
    let newer = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-b", 1))
        .unwrap();
    assert_eq!(newer.generation, 2);
    assert!(matches!(
        f.store.update_presence(
            "laptop-a",
            &UpdatePresenceRequest {
                lease_id: opened.lease_id.clone(),
                activation_id: opened.activation_id.clone(),
                generation: 1,
                sequence: 1,
                activity: ActivityStateValue::Idle,
                observed_at: None,
                location: None,
            }
        ),
        Err(StoreError::StaleLease)
    ));
    assert!(matches!(
        f.store
            .open_presence(&f.open(address.clone(), "attempt-a", 0)),
        Err(StoreError::StaleLease)
    ));
    assert!(matches!(
        f.store
            .open_presence(&f.open(address.clone(), "attempt-c", 1)),
        Err(StoreError::StaleLease)
    ));
    assert_eq!(f.store.generation(&address).unwrap().generation, 2);
}

#[test]
fn expired_and_closed_leases_remain_generation_tombstones() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    f.store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(91);
    assert!(matches!(
        f.store
            .open_presence(&f.open(address.clone(), "attempt-a", 0)),
        Err(StoreError::ExpiredLease)
    ));
    assert_eq!(f.store.generation(&address).unwrap().generation, 1);
    assert!(f.store.generation(&address).unwrap().presence.is_none());
    let reacquired = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-b", 1))
        .unwrap();
    assert_eq!(reacquired.generation, 2);
    f.store
        .close_presence(
            "laptop-a",
            &ClosePresenceRequest {
                lease_id: reacquired.lease_id,
                activation_id: reacquired.activation_id,
                generation: 2,
            },
        )
        .unwrap();
    *f.now.lock().unwrap() -= TimeDelta::seconds(1);
    assert_eq!(f.store.generation(&address).unwrap().generation, 2);
    assert!(f.store.generation(&address).unwrap().presence.is_none());
    assert!(matches!(
        f.store
            .open_presence(&f.open(address.clone(), "attempt-b", 1)),
        Err(StoreError::StaleLease)
    ));
    assert_eq!(
        f.store
            .discover(&DiscoverRequest {
                include_offline: false,
                recent_hours: None,
                realm: None,
                limit: None
            })
            .unwrap()
            .agents
            .len(),
        0
    );
}

#[test]
fn open_replay_survives_restart_without_renewing_the_lease() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    let request = f.open(address, "attempt", 0);
    let opened = f.store.open_presence(&request).unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(1);
    let clock = f.now.clone();
    let reopened =
        PresenceStore::with_clock(&f.store.path, move || *clock.lock().unwrap()).unwrap();
    let mut put = UpdatePresenceRequest {
        lease_id: opened.lease_id.clone(),
        activation_id: opened.activation_id.clone(),
        generation: opened.generation,
        sequence: u64::MAX,
        activity: ActivityStateValue::Idle,
        observed_at: None,
        location: None,
    };
    assert!(matches!(
        reopened.update_presence("laptop-a", &put),
        Err(StoreError::InvalidRequest)
    ));
    assert_eq!(reopened.open_presence(&request).unwrap(), opened);
    put.sequence = 1;
    let renewed = reopened.update_presence("laptop-a", &put).unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(1);
    let replay = reopened.open_presence(&request).unwrap();
    assert_eq!(replay.lease_id, opened.lease_id);
    assert_eq!(replay.expires_at, renewed.expires_at);
    assert!(replay.expires_at > opened.expires_at);
}

#[test]
fn renewals_do_not_change_durable_assignment_order_or_summary_timestamp() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    let original = f
        .store
        .lookup(&LookupSelector::Address(address.clone()))
        .unwrap()
        .assignment;
    *f.now.lock().unwrap() += TimeDelta::seconds(1);
    let updated = f
        .store
        .update_summary(
            "laptop-a",
            &SummaryUpdate {
                address: address.clone(),
                summary: Some("working on presence".into()),
            },
        )
        .unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(1);
    let opened = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(10);
    let presence = f
        .store
        .update_presence(
            "laptop-a",
            &UpdatePresenceRequest {
                lease_id: opened.lease_id.clone(),
                activation_id: opened.activation_id.clone(),
                generation: opened.generation,
                sequence: 1,
                activity: ActivityStateValue::Idle,
                observed_at: None,
                location: None,
            },
        )
        .unwrap();
    let retry = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    assert_eq!(retry.lease_id, presence.lease_id);
    assert_eq!(retry.expires_at, presence.expires_at);
    let assignment = f
        .store
        .lookup(&LookupSelector::Address(address))
        .unwrap()
        .assignment;
    assert_eq!(assignment.updated_at, updated.updated_at);
    assert_eq!(assignment.summary, updated.summary);
    assert!(assignment.updated_at > original.updated_at);
    assert_eq!(presence.activity_updated_at, *f.now.lock().unwrap());
}

#[test]
fn store_rejects_allocated_untagged_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-fresh.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE unrelated(value TEXT);")
        .unwrap();
    drop(db);
    assert!(PresenceStore::open(path).is_err());
}

#[test]
fn concurrent_registration_allocates_one_stable_identity() {
    let f = Fixture::new();
    let request = RegisterRequest {
        session_file: "/sessions/concurrent.json".into(),
        harness_id: Some("runtime-1".into()),
        realm: Some("Earth".into()),
        family: None,
    };
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let workers = (0..8)
        .map(|_| {
            let store = f.store.clone();
            let request = request.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.register(&request, "laptop-a").unwrap()
            })
        })
        .collect::<Vec<_>>();
    let assignments = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert!(assignments
        .iter()
        .all(|assignment| assignment == &assignments[0]));
}

#[test]
fn sequence_retries_are_noops_and_do_not_extend_lease() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    let opened = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(10);
    let newer = f
        .store
        .update_presence(
            "laptop-a",
            &UpdatePresenceRequest {
                lease_id: opened.lease_id.clone(),
                activation_id: opened.activation_id.clone(),
                generation: 1,
                sequence: 3,
                activity: ActivityStateValue::Idle,
                observed_at: None,
                location: None,
            },
        )
        .unwrap();
    *f.now.lock().unwrap() += TimeDelta::seconds(5);
    let delayed = f
        .store
        .update_presence(
            "laptop-a",
            &UpdatePresenceRequest {
                lease_id: opened.lease_id.clone(),
                activation_id: opened.activation_id.clone(),
                generation: 1,
                sequence: 2,
                activity: ActivityStateValue::Working,
                observed_at: None,
                location: None,
            },
        )
        .unwrap();
    assert_eq!(delayed, newer);
    let retry = f
        .store
        .open_presence(&f.open(address.clone(), "attempt-a", 0))
        .unwrap();
    assert_eq!(retry.lease_id, newer.lease_id);
    assert_eq!(retry.expires_at, newer.expires_at);
    let current = f.store.generation(&address).unwrap().presence.unwrap();
    assert_eq!(current.activity, ActivityStateValue::Idle);
    assert_eq!(current.expires_at, newer.expires_at);
}

#[test]
fn stale_machine_and_activation_cannot_mutate_a_lease() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/s.json");
    let opened = f
        .store
        .open_presence(&f.open(address, "attempt-a", 0))
        .unwrap();
    let mut update = UpdatePresenceRequest {
        lease_id: opened.lease_id.clone(),
        activation_id: "wrong-activation".into(),
        generation: 1,
        sequence: 1,
        activity: ActivityStateValue::Idle,
        observed_at: None,
        location: None,
    };
    assert!(matches!(
        f.store.update_presence("laptop-a", &update),
        Err(StoreError::StaleLease)
    ));
    update.activation_id = opened.activation_id;
    assert!(matches!(
        f.store.update_presence("workstation-b", &update),
        Err(StoreError::Forbidden)
    ));
}

#[test]
fn concurrent_open_uses_generation_compare_and_swap() {
    let f = Fixture::new();
    let address = f.address("laptop-a", "/sessions/concurrent.json");
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let workers = (0..8)
        .map(|index| {
            let store = f.store.clone();
            let request = OpenPresenceRequest {
                address: address.clone(),
                activation_id: format!("activation-{index}"),
                expected_generation: 0,
                client_attempt_id: format!("attempt-{index}"),
                activity: ActivityStateValue::Working,
                observed_at: None,
                location: None,
            };
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.open_presence(&request)
            })
        })
        .collect::<Vec<_>>();
    let outcomes = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|result| matches!(result, Err(StoreError::StaleLease)))
            .count(),
        7
    );
    assert_eq!(f.store.generation(&address).unwrap().generation, 1);
}
