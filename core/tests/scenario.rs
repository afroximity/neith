use neith_contracts::*;
use neith_core::{should_speak, Core, Decision, FakeProvider};
use neith_simulated_printer::SimulatedPrinter;
use neith_thermal::ThermalRenderer;
use std::fs;
use tempfile::TempDir;

fn event() -> Event {
    serde_json::from_str(include_str!("../../patterns/manual-observation/event.json")).unwrap()
}
fn setup() -> (TempDir, Core, SimulatedPrinter) {
    let dir = TempDir::new().unwrap();
    let core = Core::open(&dir.path().join("neith.db")).unwrap();
    let printer = SimulatedPrinter {
        output: dir.path().join("output"),
    };
    (dir, core, printer)
}
fn request(e: &Event) -> DeliveryRequest {
    DeliveryRequest {
        event_id: e.event_id,
        delivery_id: e.event_id,
        created_at: e.created_at,
        intent: FakeProvider.intent(&e.payload, e.privacy),
    }
}
#[test]
fn deterministic_policy_selects_and_suppresses() {
    let mut e = event();
    assert_eq!(should_speak(&e), Decision::Speak);
    e.privacy = Privacy::Private;
    assert_eq!(
        should_speak(&e),
        Decision::Suppress("private_channel_unavailable")
    );
    e = event();
    e.urgency = Urgency::Low;
    assert_eq!(should_speak(&e), Decision::Suppress("low_urgency"));
    e = event();
    e.event_type = "unknown".into();
    assert_eq!(
        should_speak(&e),
        Decision::Suppress("unsupported_event_type")
    );
}
#[test]
fn stable_thermal_fixture() {
    let payload = ThermalRenderer.render(&request(&event())).unwrap();
    assert_eq!(
        payload.text,
        include_str!("../../scenarios/fixtures/manual-observation.txt")
    );
    assert!(payload.text.lines().all(|line| line.chars().count() <= 32));
}
#[test]
fn end_to_end_restart_pause_dedupe_and_private_suppression() {
    let (dir, mut core, printer) = setup();
    core.pause(true).unwrap();
    assert!(core.inject(&event(), &printer, false).unwrap());
    assert!(!core.tick(&ThermalRenderer, &printer).unwrap());
    assert!(!printer.output.exists());
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(core.status().unwrap()["paused"], true);
    assert_eq!(core.status().unwrap()["memory_records"], 1);
    core.pause(false).unwrap();
    assert!(core.tick(&ThermalRenderer, &printer).unwrap());
    assert!(!core.inject(&event(), &printer, false).unwrap());
    assert!(!core.tick(&ThermalRenderer, &printer).unwrap());
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    let mut private = event();
    private.event_id = uuid::Uuid::new_v4();
    private.privacy = Privacy::Private;
    private.payload.message = "PRIVATE-CONTENT-MUST-NOT-LEAK".into();
    core.inject(&private, &printer, false).unwrap();
    assert!(!core.tick(&ThermalRenderer, &printer).unwrap());
    let status = core.status().unwrap();
    assert_eq!(status["events"][0]["state"], "delivered");
    assert_eq!(status["events"][0]["attempts"], 1);
    assert_eq!(status["events"][1]["state"], "suppressed");
    assert!(!status.to_string().contains("PRIVATE-CONTENT"));
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("neith.db")).unwrap();
    let (body, rendered, receipt): (String, String, String) = db
        .query_row(
            "SELECT body,rendered,receipt FROM events WHERE state='delivered'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Event>(&body).unwrap(), event());
    assert!(rendered.contains("NEITH"));
    let receipt: DeliveryReceipt = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt.event_id, event().event_id);
    assert_eq!(
        fs::read_to_string(printer.output.join(receipt.artifact)).unwrap(),
        include_str!("../../scenarios/fixtures/manual-observation.txt")
    );
}
#[test]
fn failure_preserves_source_and_can_be_retried_once_repaired() {
    let (dir, mut core, printer) = setup();
    fs::write(&printer.output, "not a directory").unwrap();
    core.inject(&event(), &printer, false).unwrap();
    core.tick(&ThermalRenderer, &printer).unwrap();
    assert_eq!(core.status().unwrap()["events"][0]["state"], "failed");
    assert!(!core.tick(&ThermalRenderer, &printer).unwrap()); // no retry loop
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    fs::remove_file(&printer.output).unwrap();
    assert!(core.retry(&event().event_id.to_string()).unwrap());
    core.tick(&ThermalRenderer, &printer).unwrap();
    assert_eq!(core.status().unwrap()["events"][0]["attempts"], 2);
    assert_eq!(core.status().unwrap()["events"][0]["state"], "delivered");
    assert!(!core.retry(&event().event_id.to_string()).unwrap());
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    let db = rusqlite::Connection::open(dir.path().join("neith.db")).unwrap();
    let source: String = db
        .query_row("SELECT body FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(serde_json::from_str::<Event>(&source).unwrap(), event());
}
#[test]
fn artifact_published_before_database_commit_is_reused() {
    let (_dir, mut core, printer) = setup();
    core.inject(&event(), &printer, false).unwrap();
    let req = request(&event());
    let payload = ThermalRenderer.render(&req).unwrap();
    let first = printer.deliver(&req, &payload).unwrap(); // simulated crash window
    core.tick(&ThermalRenderer, &printer).unwrap();
    assert_eq!(printer.deliver(&req, &payload).unwrap(), first);
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    assert_eq!(core.status().unwrap()["events"][0]["attempts"], 1);
}
#[test]
fn conflicting_event_id_is_rejected_and_fake_provider_is_optional() {
    let (_dir, mut core, printer) = setup();
    core.inject(&event(), &printer, true).unwrap();
    let mut changed = event();
    changed.payload.message = "different".into();
    assert!(core.inject(&changed, &printer, false).is_err());
    assert_eq!(
        FakeProvider.intent(&event().payload, Privacy::Public).text,
        event().payload.message
    );
    assert_eq!(core.status().unwrap()["memory_records"], 1);
}
#[test]
fn simulator_rejects_private_and_detects_damaged_artifacts() {
    let (_dir, _core, printer) = setup();
    let mut req = request(&event());
    req.intent.privacy = Privacy::Private;
    assert!(printer
        .deliver(&req, &ThermalRenderer.render(&req).unwrap())
        .is_err());
    assert!(!printer.output.exists());
    req.intent.privacy = Privacy::Public;
    let payload = ThermalRenderer.render(&req).unwrap();
    let receipt = printer.deliver(&req, &payload).unwrap();
    fs::write(printer.output.join(&receipt.artifact), "damaged").unwrap();
    assert!(printer.deliver(&req, &payload).is_err());
}

#[test]
fn concurrent_workers_publish_one_job() {
    let (dir, mut core, printer) = setup();
    core.inject(&event(), &printer, false).unwrap();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let db = dir.path().join("neith.db");
        let output = printer.output.clone();
        handles.push(std::thread::spawn(move || {
            let mut core = Core::open(&db).unwrap();
            core.tick(&ThermalRenderer, &SimulatedPrinter { output })
                .unwrap()
        }));
    }
    let completed = handles
        .into_iter()
        .filter_map(|h| h.join().unwrap().then_some(()))
        .count();
    assert_eq!(completed, 1);
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    assert_eq!(core.status().unwrap()["events"][0]["attempts"], 1);
}

#[test]
fn unknown_database_version_is_preserved_and_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA user_version=99;").unwrap();
    assert!(Core::open(&path).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        99
    );
}

#[test]
fn heartbeat_requires_a_live_worker_tick() {
    let (_dir, mut core, printer) = setup();
    assert!(!core.healthy().unwrap());
    core.pause(true).unwrap();
    core.tick(&ThermalRenderer, &printer).unwrap();
    assert!(core.healthy().unwrap());
}
