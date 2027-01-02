//! External machine reservations: lifecycle, additive stacking, expiry, RBAC,
//! and atomic capacity enforcement during offer creation (including physical
//! host propagation to guest workers).

use crate::common::{GIB, boot, fixture, heartbeat, vector};
use bella_core::UnixMillis;
use bella_core::api::Role;
use bella_core::machine::ReservationShare;
use bella_core::resources::ResourceVector;
use bella_ledger::LedgerError;
use std::time::Duration;

#[test]
fn external_reservation_lifecycle_stacks_renews_releases_and_expires() {
    let f = fixture();
    let other_dev = f
        .ledger
        .create_principal("other-dev", Role::Developer, "hash-other-dev")
        .unwrap()
        .id;
    let machine = f.machine("maxis"); // 16 CPUs, 64 GiB

    let exp_1 = f.now().plus_secs(3600);
    let r1 = f
        .ledger
        .create_reservation(
            &f.dev,
            &machine,
            &ReservationShare::Percent {
                cpu_percent: 25,
                memory_percent: 25,
                disk_bytes: 0,
            },
            "DeepTest2 session",
            Some(exp_1),
        )
        .unwrap();
    assert!(!r1.exclusive);
    assert_eq!(r1.resources.cpu_milli, 4000);
    assert_eq!(r1.resources.memory_bytes, (64 * GIB / 100) * 25);

    // A second concurrent reservation (indefinite, explicit resources) stacks cleanly.
    let r2 = f
        .ledger
        .create_reservation(
            &f.admin,
            &machine,
            &ReservationShare::Resources {
                cpu_milli: 2000,
                memory_bytes: 8 * GIB,
                disk_bytes: 10 * GIB,
            },
            "local containers",
            None,
        )
        .unwrap();

    let view = f.ledger.machine_view(&machine).unwrap();
    assert!(!view.external_exclusive);
    assert_eq!(view.external_reservations.len(), 2);
    assert_eq!(view.external_reserved.cpu_milli, 6000);
    assert_eq!(
        view.external_reserved.memory_bytes,
        (64 * GIB / 100) * 25 + 8 * GIB
    );
    assert_eq!(view.external_reserved.disk_bytes, 10 * GIB);
    assert_eq!(f.ledger.list_reservations(None).unwrap().len(), 2);
    assert_eq!(f.ledger.list_reservations(Some(&machine)).unwrap().len(), 2);

    // Another non-admin developer cannot renew or release `r1`.
    let denied = f
        .ledger
        .renew_reservation(&other_dev, false, &r1.id, Some(exp_1.plus_secs(60)))
        .unwrap_err();
    assert!(matches!(denied, LedgerError::PolicyDenied(_)));
    let denied = f
        .ledger
        .release_reservation(&other_dev, false, &r1.id, "nope")
        .unwrap_err();
    assert!(matches!(denied, LedgerError::PolicyDenied(_)));

    // Owner can renew `r1`.
    let exp_2 = f.now().plus_secs(7200);
    let renewed = f
        .ledger
        .renew_reservation(&f.dev, false, &r1.id, Some(exp_2))
        .unwrap();
    assert_eq!(renewed.expires_at, Some(exp_2));

    // Releasing `r2` frees only its slice.
    let released = f
        .ledger
        .release_reservation(&f.admin, true, &r2.id, "done")
        .unwrap();
    assert!(released.released_at.is_some());
    let view = f.ledger.machine_view(&machine).unwrap();
    assert_eq!(view.external_reservations.len(), 1);
    assert_eq!(view.external_reserved.cpu_milli, 4000);

    // Before expiry: nothing is due.
    assert!(!f.ledger.has_expiring_reservations(f.now()).unwrap());
    // Advance past `exp_2`: sweep expires `r1` and clears the machine.
    f.clock.advance(Duration::from_secs(7201));
    assert!(f.ledger.has_expiring_reservations(f.now()).unwrap());
    let expired = f.ledger.expire_reservations(f.now()).unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id, r1.id);
    assert_eq!(expired[0].release_reason.as_deref(), Some("expired"));
    let view = f.ledger.machine_view(&machine).unwrap();
    assert!(view.external_reservations.is_empty());
    assert!(view.external_reserved.is_zero());

    // An indefinite reservation survives any clock advance.
    let indef = f
        .ledger
        .create_reservation(
            &f.admin,
            &machine,
            &ReservationShare::Whole,
            "maintenance",
            None,
        )
        .unwrap();
    assert!(indef.exclusive);
    f.clock.advance(Duration::from_secs(30 * 86_400));
    assert!(!f.ledger.has_expiring_reservations(f.now()).unwrap());
    assert!(f.ledger.expire_reservations(f.now()).unwrap().is_empty());
    assert!(f.ledger.machine_view(&machine).unwrap().external_exclusive);
    assert_eq!(f.ledger.reservation(&indef.id).unwrap().id, indef.id);
    assert!(f.now() > UnixMillis(0));
}

#[test]
fn atomic_offer_respects_external_reservations_and_physical_host() {
    let f = fixture();
    let host = f.machine("server1"); // 16 CPUs, 64 GiB -> dedicated ceiling 14.4 CPUs, 57.6 GiB
    let mut hb = heartbeat(&host, &boot(1), 1, 1);
    hb.effective_budget = f.ledger.machine_view(&host).unwrap().managed_ceiling;
    f.ledger.record_heartbeat(&hb).unwrap();
    let guest = f.machine("server1-vm");
    let mut guest_policy = f.ledger.machine_policy(&guest).unwrap();
    guest_policy.physical_host = Some(host.clone());
    f.ledger
        .replace_machine_policy(&f.admin, &guest, &guest_policy)
        .unwrap();

    // Reserve 50% (8 CPUs, 32 GiB) externally on the host -> remaining ceiling = 6.4 CPUs, 25.6 GiB.
    let partial = f
        .ledger
        .create_reservation(
            &f.admin,
            &host,
            &ReservationShare::Percent {
                cpu_percent: 50,
                memory_percent: 50,
                disk_bytes: 0,
            },
            "fuzzing",
            None,
        )
        .unwrap();

    let big = f.submit("app");
    let small = f.submit("app");
    let host_ceiling = f.ledger.machine_view(&host).unwrap().managed_ceiling;
    // Offer of 7 CPUs exceeds remaining 6.4 CPUs even when `capacity` is the full baseline ceiling.
    let err = f
        .ledger
        .create_offer(
            &big,
            &host,
            &vector(7000, 4),
            &host_ceiling,
            None,
            f.expiry(),
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::Capacity { .. }), "{err:?}");

    // Offer of 6 CPUs fits within remaining 6.4 CPUs.
    f.ledger
        .create_offer(
            &small,
            &host,
            &vector(6000, 4),
            &host_ceiling,
            None,
            f.expiry(),
        )
        .unwrap();

    // A guest on the same physical host sees the host's remaining budget (only 0.4 CPUs left).
    let guest_job = f.submit("app");
    let guest_cap = ResourceVector::new(8000, 32 * GIB, 100 * GIB);
    let err = f
        .ledger
        .create_offer(
            &guest_job,
            &guest,
            &vector(1000, 2),
            &guest_cap,
            None,
            f.expiry(),
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::Capacity { .. }), "{err:?}");

    // Add a whole-machine reservation on the host: both host and guest reject any new offer.
    f.ledger
        .release_reservation(&f.admin, true, &partial.id, "switching to whole")
        .unwrap();
    let _whole = f
        .ledger
        .create_reservation(&f.admin, &host, &ReservationShare::Whole, "exclusive", None)
        .unwrap();
    let host_job = f.submit("app");
    let err = f
        .ledger
        .create_offer(
            &host_job,
            &host,
            &vector(500, 1),
            &host_ceiling,
            None,
            f.expiry(),
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::PolicyDenied(_)), "{err:?}");

    let err = f
        .ledger
        .create_offer(
            &guest_job,
            &guest,
            &vector(500, 1),
            &guest_cap,
            None,
            f.expiry(),
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::PolicyDenied(_)), "{err:?}");
}

#[test]
fn allow_idle_entry_persists_in_machine_status_and_enforces_single_attempt() {
    let f = fixture();
    let host = f.machine("server1"); // 16 CPUs, 64 GiB -> dedicated ceiling 57.6 GiB
    let mut hb = heartbeat(&host, &boot(1), 1, 1);
    hb.effective_budget = ResourceVector::new(14_400, 6 * GIB, 200 * GIB);
    hb.allow_idle_entry = true;
    f.ledger.record_heartbeat(&hb).unwrap();

    let status = f.ledger.machine_status(&host).unwrap();
    assert!(status.allow_idle_entry);
    assert_eq!(
        status
            .view
            .effective_budget
            .as_ref()
            .map(|v| v.memory_bytes),
        Some(6 * GIB)
    );

    // While idle, `create_offer` permits one large job above live 6 GiB headroom
    // up to the static ceiling.
    let first = f.submit("app");
    let second = f.submit("app");
    let idle_cap = ResourceVector::new(14_400, 12 * GIB, 200 * GIB);
    f.ledger
        .create_offer(
            &first,
            &host,
            &vector(2000, 12),
            &idle_cap,
            None,
            f.expiry(),
        )
        .unwrap();

    // A second concurrent offer must be rejected atomically even if the caller
    // passes a generous `capacity`: the host is no longer idle (`n == 1`), so
    // `check_physical_budget` falls back to live `effective_budget` (6 GiB).
    let err = f
        .ledger
        .create_offer(
            &second,
            &host,
            &vector(2000, 2),
            &idle_cap,
            None,
            f.expiry(),
        )
        .unwrap_err();
    assert!(matches!(err, LedgerError::Capacity { .. }), "{err:?}");

    // Disconnecting clears `allow_idle_entry`.
    assert!(f.ledger.machine_disconnected(&host, 1).unwrap());
    assert!(!f.ledger.machine_status(&host).unwrap().allow_idle_entry);
}
