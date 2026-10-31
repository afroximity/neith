//! M1-09: scenario files, side-effect-free preview, demo message.
use neith_core::demo::{
    self, demo_event, preview, scenario_inject, scenario_preview, sha256_hex, Scenario,
};
use neith_core::{Core, Registry, RuntimeConfig};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};
use tempfile::TempDir;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}
fn printer_poc() -> Scenario {
    Scenario::load(&repo().join("scenarios/printer_poc.yaml")).unwrap()
}
/// The owner's XPrinter profile: 80 mm, CP437 with the Turkish fallback.
fn escpos_file(out: &Path) -> Registry {
    Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"printer-1\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp437\", codepage_index = 0 }}\n\
             transport = {{ kind = \"file\", path = \"{}\" }}\n",
            out.display()
        ),
        out,
    )
    .unwrap()
}
fn artifacts(output: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(output)
        .map(|d| {
            d.map(|e| e.unwrap().path())
                .filter(|p| !p.file_name().unwrap().to_string_lossy().starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}
/// `demo::command` under the M1 intake policy (`Core::open`'s config).
fn command(args: &[String], registry: &Registry, fake: bool, db: &Path) -> anyhow::Result<()> {
    demo::command(args, registry, fake, db, &RuntimeConfig::unrestricted())
}
fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// Golden preview of `scenario run --preview`. Set NEITH_BLESS=1 to rewrite.
#[test]
fn printer_poc_preview_is_stable() {
    let dir = TempDir::new().unwrap();
    let scenario = printer_poc();
    assert_eq!(scenario.name, "printer_poc");
    let outcomes = scenario_preview(&scenario, &escpos_file(dir.path()), false).unwrap();
    assert_eq!(outcomes.len(), 1);
    let o = &outcomes[0];
    assert_eq!(o.decision, "eligible_public_observation");
    assert_eq!(o.instrument.as_deref(), Some("printer-1"));
    let text: String = outcomes
        .iter()
        .map(|o| o.payload.as_ref().unwrap().preview.as_str())
        .collect();
    assert!(text.lines().all(|l| l.chars().count() <= 48));
    assert!(text.lines().count() > 5, "the sample wraps");
    // CP437 has no ğşıİĞŞ: they fall back to plain letters; üöç survive.
    assert!(!text.contains(['ğ', 'ş', 'ı', 'İ', 'Ğ', 'Ş']));
    assert!(["ü", "ö", "ç", "Ü", "Ö", "Ç"]
        .iter()
        .all(|c| text.contains(c)));
    let fixture = repo().join("scenarios/fixtures/printer_poc-80mm.txt");
    if std::env::var_os("NEITH_BLESS").is_some() {
        fs::write(&fixture, &text).unwrap();
    }
    assert_eq!(text, fs::read_to_string(&fixture).unwrap());
    let json = o.to_json();
    assert_eq!(json["sha256"], o.sha256().unwrap());
    assert_eq!(json["bytes"], o.payload.as_ref().unwrap().body.len());
    assert_eq!(json["preview"], text);
}

#[test]
fn preview_writes_nothing() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("state/neith.db");
    let registry = escpos_file(&out);
    preview(&registry, &demo_event(chrono::Utc::now()), false).unwrap();
    scenario_preview(&printer_poc(), &registry, true).unwrap();
    let file = repo().join("scenarios/printer_poc.yaml");
    let file = file.to_str().unwrap();
    command(
        &args(&["scenario", "run", file, "--preview"]),
        &registry,
        false,
        &db,
    )
    .unwrap();
    command(
        &args(&["demo", "printer", "--preview"]),
        &registry,
        false,
        &db,
    )
    .unwrap();
    assert!(!db.exists() && !db.parent().unwrap().exists());
    assert!(artifacts(&out).is_empty() && !out.exists());

    // An existing database stays byte-identical.
    let mut core = Core::open(&db).unwrap();
    scenario_inject(&mut core, &printer_poc(), &registry, false).unwrap();
    drop(core);
    let before = fs::read(&db).unwrap();
    command(
        &args(&["scenario", "run", file, "--preview"]),
        &registry,
        false,
        &db,
    )
    .unwrap();
    assert_eq!(fs::read(&db).unwrap(), before);
    assert!(artifacts(&out).is_empty());
}

#[test]
fn preview_matches_file_delivery_for_demo_and_scenario() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let registry = escpos_file(&out);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    // Physical instruments start disabled (M1-06).
    core.set_delivery(&registry, "printer-1", true).unwrap();
    let mut events = printer_poc().events;
    events.push(demo_event(chrono::Utc::now()));
    for event in &events {
        let previewed = preview(&registry, event, true).unwrap();
        let payload = previewed.payload.clone().unwrap();
        assert!(core.inject(event, &registry, true).unwrap());
        assert_eq!(
            core.rendered_digest(&event.event_id.to_string()).unwrap(),
            None
        );
        assert!(core.tick(&registry).unwrap());
        let artifact = artifacts(&out)
            .into_iter()
            .find(|p| p.to_string_lossy().ends_with(&event.event_id.to_string()))
            .unwrap();
        let sent = fs::read(artifact.join("print.bin")).unwrap();
        assert_eq!(sent, payload.body);
        assert_eq!(sha256_hex(&sent), previewed.sha256().unwrap());
        assert_eq!(
            fs::read_to_string(artifact.join("preview.txt")).unwrap(),
            payload.preview
        );
        // The stored payload is exposed only as hash and size.
        assert_eq!(
            core.rendered_digest(&event.event_id.to_string()).unwrap(),
            Some((previewed.sha256().unwrap(), payload.body.len()))
        );
    }
    assert_eq!(artifacts(&out).len(), 2);
    assert_eq!(core.rendered_digest("unknown").unwrap(), None);
}

/// A fake LAN printer that answers "ready" to `DLE EOT 1..4` and reports the job body.
fn ready_printer() -> (u16, mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let ready = [0x16, 0x12, 0x12, 0x12];
            let mut body = Vec::new();
            let answered = (1..=4u8).all(|n| {
                let mut q = [0u8; 3];
                s.read_exact(&mut q).is_ok()
                    && q == [0x10, 0x04, n]
                    && s.write_all(&[ready[n as usize - 1]]).is_ok()
            });
            if answered {
                let _ = s.read_to_end(&mut body);
            }
            if tx.send(body).is_err() {
                return;
            }
        }
    });
    (port, rx)
}

#[test]
fn preview_matches_tcp_raw_delivery() {
    let dir = TempDir::new().unwrap();
    let (port, bodies) = ready_printer();
    let registry = Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"printer-1\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp437\", codepage_index = 0 }}\n\
             transport = {{ kind = \"tcp-raw\", host = \"127.0.0.1\", port = {port}, write_timeout_ms = 1000, status_timeout_ms = 500 }}\n"
        ),
        dir.path(),
    )
    .unwrap();
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    // Physical instruments start disabled (M1-06).
    core.set_delivery(&registry, "printer-1", true).unwrap();
    let mut events = printer_poc().events;
    events.push(demo_event(chrono::Utc::now()));
    for event in &events {
        let previewed = preview(&registry, event, false).unwrap();
        core.inject(event, &registry, false).unwrap();
        assert!(core.tick(&registry).unwrap());
        let sent = bodies.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(sent, previewed.payload.unwrap().body);
        assert_eq!(
            core.rendered_digest(&event.event_id.to_string()).unwrap(),
            Some((sha256_hex(&sent), sent.len()))
        );
    }
}

#[test]
fn replay_deduplicates_and_prints_once() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let registry = escpos_file(&out);
    let db = dir.path().join("neith.db");
    let mut core = Core::open(&db).unwrap();
    let scenario = printer_poc();
    let first = scenario_inject(&mut core, &scenario, &registry, false).unwrap();
    assert!(first.iter().all(|(_, recorded)| *recorded));
    while core.tick(&registry).unwrap() {}
    let by_name = Scenario::load_named(&repo().join("scenarios"), "printer_poc").unwrap();
    let second = scenario_inject(&mut core, &by_name, &registry, false).unwrap();
    assert_eq!(second.len(), first.len());
    assert!(second.iter().all(|(_, recorded)| !*recorded));
    assert!(!core.tick(&registry).unwrap());
    // The command path deduplicates too.
    drop(core);
    command(
        &args(&[
            "scenario",
            "run",
            repo().join("scenarios/printer_poc.yaml").to_str().unwrap(),
        ]),
        &registry,
        false,
        &db,
    )
    .unwrap();
    let mut core = Core::open(&db).unwrap();
    assert!(!core.tick(&registry).unwrap());
    assert_eq!(artifacts(&out).len(), 1);
    assert_eq!(
        core.status(&registry).unwrap()["events"][0]["state"],
        "delivered"
    );
}

#[test]
fn demo_uses_a_fresh_event_each_run() {
    let now = chrono::Utc::now();
    let (a, b) = (demo_event(now), demo_event(now));
    assert_ne!(a.event_id, b.event_id);
    a.validate().unwrap();
    assert!(a.payload.message.contains(demo::DEMO_SAMPLE_LINE));
    assert!(a.payload.message.lines().all(|l| l.chars().count() <= 32));
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let registry = escpos_file(&out);
    let db = dir.path().join("neith.db");
    for _ in 0..2 {
        command(&args(&["demo", "printer"]), &registry, false, &db).unwrap();
    }
    let mut core = Core::open(&db).unwrap();
    while core.tick(&registry).unwrap() {}
    assert_eq!(artifacts(&out).len(), 2);
    for bad in [
        &["demo", "printer", "--wait"][..],
        &["demo", "printer", "--wait", "0"],
        &["demo", "printer", "--wait", "601"],
        &["demo", "printer", "--preview", "--wait", "5"],
        &["demo", "printer", "--preview", "--preview"],
        &["demo", "phone"],
        &["scenario", "replay", "../printer_poc"],
        &["scenario", "walk", "x"],
    ] {
        assert!(
            command(&args(bad), &registry, false, &db).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn demo_wait_reports_same_content_once_delivered() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("out");
    let db = dir.path().join("neith.db");
    // A worker on another connection delivers while `demo --wait` polls.
    let worker_db = db.clone();
    let worker_out = out.clone();
    let worker = std::thread::spawn(move || {
        let registry = escpos_file(&worker_out);
        let mut core = Core::open(&worker_db).unwrap();
        for _ in 0..40 {
            if core.tick(&registry).unwrap() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no demo job");
    });
    let registry = escpos_file(&out);
    command(
        &args(&["demo", "printer", "--wait", "10"]),
        &registry,
        false,
        &db,
    )
    .unwrap();
    worker.join().unwrap();
    let core = Core::open(&db).unwrap();
    assert_eq!(
        core.status(&registry).unwrap()["events"][0]["state"],
        "delivered"
    );
    let id = core.status(&registry).unwrap()["events"][0]["event_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (hash, len) = core.rendered_digest(&id).unwrap().unwrap();
    let sent = fs::read(artifacts(&out)[0].join("print.bin")).unwrap();
    assert_eq!((hash, len), (sha256_hex(&sent), sent.len()));
}

fn scenario_yaml(events: &str) -> String {
    format!("name: t\nevents:\n{events}")
}
fn event_yaml(id: &str, message: &str) -> String {
    format!(
        "  - event_id: {id}\n    schema_version: 1\n    event_type: observation.manual\n    \
         created_at: \"2026-10-31T12:00:00Z\"\n    source: test\n    payload:\n      \
         message: \"{message}\"\n    thread_id: null\n    privacy: public\n    urgency: normal\n    \
         delivery_state: pending\n"
    )
}

#[test]
fn parser_rejects_bad_scenarios() {
    let a = "11111111-1111-4111-8111-111111111111";
    let ok = scenario_yaml(&event_yaml(a, "hello"));
    Scenario::parse(ok.as_bytes()).unwrap();
    let err = |text: &str| Scenario::parse(text.as_bytes()).unwrap_err().to_string();
    // Unknown fields, top level and inside an event; the error never echoes values.
    let e = err(&format!("{ok}secret_field: hunter2\n"));
    assert_eq!(e, "invalid scenario YAML");
    assert_eq!(
        err(&ok.replace("source: test", "source: test\n    extra: hunter2")),
        "invalid scenario YAML"
    );
    assert_eq!(err("name: [unclosed hunter2"), "invalid scenario YAML");
    // Duplicate IDs.
    let dup = scenario_yaml(&(event_yaml(a, "one") + &event_yaml(a, "two")));
    assert_eq!(err(&dup), "duplicate event ID in scenario");
    // Too many events, and none.
    let many: String = (0..21)
        .map(|i| event_yaml(&format!("11111111-1111-4111-8111-{i:012}"), "x"))
        .collect();
    assert!(err(&scenario_yaml(&many)).contains("1..=20 events"));
    assert!(err("name: t\nevents: []\n").contains("1..=20 events"));
    // Invalid event (contract validation).
    let bad = ok.replace("delivery_state: pending", "delivery_state: delivered");
    assert_eq!(
        err(&bad),
        "scenario event 1: incoming event must be pending"
    );
    assert!(
        err(&ok.replace("message: \"hello\"", "message: \" \"")).starts_with("scenario event 1")
    );
    // Names.
    for name in ["Upper", "a/b", "", "a.b", &"x".repeat(65)] {
        assert_eq!(
            err(&ok.replace("name: t", &format!("name: \"{name}\""))),
            "invalid scenario name"
        );
    }
    assert!(demo::valid_name("printer_poc-2"));
    assert!(Scenario::load_named(&repo().join("scenarios"), "../scenarios/printer_poc").is_err());
    // Size limit.
    let padded = format!("{ok}#{}\n", "x".repeat(demo::MAX_SCENARIO_BYTES));
    assert_eq!(err(&padded), "scenario file too large");
    // A file declaring another name is refused by name lookup.
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("other.yaml"), &ok).unwrap();
    assert!(Scenario::load_named(dir.path(), "other").is_err());
    fs::write(dir.path().join("t.yaml"), &ok).unwrap();
    assert_eq!(
        Scenario::load_named(dir.path(), "t").unwrap().events.len(),
        1
    );
}
