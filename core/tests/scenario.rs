use neith_contracts::*;
use neith_core::{should_speak, Core, Decision, FakeProvider, Registry};
use neith_text_preview::TextPreview;
use std::{fs, path::PathBuf};
use tempfile::TempDir;

/// The M0 simulator wiring: registry plus the output directory it writes to.
struct Printer {
    registry: Registry,
    output: PathBuf,
}
impl Printer {
    fn new(output: PathBuf) -> Self {
        Self {
            registry: Registry::simulator(&output),
            output,
        }
    }
    fn instrument(&self) -> &neith_core::Instrument {
        self.registry.get("simulated-printer-1").unwrap()
    }
    fn deliver(
        &self,
        req: &DeliveryRequest,
        payload: &RenderedPayload,
    ) -> anyhow::Result<DeliveryReceipt> {
        self.instrument().deliver(req, payload)
    }
}

fn event() -> Event {
    serde_json::from_str(include_str!("../../patterns/manual-observation/event.json")).unwrap()
}
fn setup() -> (TempDir, Core, Printer) {
    let dir = TempDir::new().unwrap();
    let core = Core::open(&dir.path().join("neith.db")).unwrap();
    let printer = Printer::new(dir.path().join("output"));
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
    assert_eq!(should_speak(&e), Decision::Speak(ChannelClass::PrintPublic));
    e.privacy = Privacy::Private;
    assert_eq!(
        should_speak(&e),
        Decision::Speak(ChannelClass::PrintPrivate)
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
    let payload = TextPreview::default().render(&request(&event())).unwrap();
    assert_eq!(payload.body, payload.preview.as_bytes());
    assert_eq!(
        payload.preview,
        include_str!("../../scenarios/fixtures/manual-observation.txt")
    );
    assert!(payload
        .preview
        .lines()
        .all(|line| line.chars().count() <= 32));
}
#[test]
fn end_to_end_restart_pause_dedupe_and_private_suppression() {
    let (dir, mut core, printer) = setup();
    core.pause(true).unwrap();
    assert!(core.inject(&event(), &printer.registry, false).unwrap());
    assert!(!core.tick(&printer.registry).unwrap());
    assert!(!printer.output.exists());
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(core.status().unwrap()["paused"], true);
    assert_eq!(core.status().unwrap()["memory_records"], 1);
    core.pause(false).unwrap();
    assert!(core.tick(&printer.registry).unwrap());
    assert!(!core.inject(&event(), &printer.registry, false).unwrap());
    assert!(!core.tick(&printer.registry).unwrap());
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    let mut private = event();
    private.event_id = uuid::Uuid::new_v4();
    private.privacy = Privacy::Private;
    private.payload.message = "PRIVATE-CONTENT-MUST-NOT-LEAK".into();
    core.inject(&private, &printer.registry, false).unwrap();
    assert!(!core.tick(&printer.registry).unwrap());
    let status = core.status().unwrap();
    assert_eq!(status["events"][0]["state"], "delivered");
    assert_eq!(status["events"][0]["attempts"], 1);
    assert_eq!(status["events"][1]["state"], "suppressed");
    assert_eq!(
        status["events"][1]["decision"],
        "private_channel_unavailable"
    );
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
        fs::read_to_string(printer.output.join(receipt.artifact.unwrap())).unwrap(),
        include_str!("../../scenarios/fixtures/manual-observation.txt")
    );
}
#[test]
fn failure_preserves_source_and_can_be_retried_once_repaired() {
    let (dir, mut core, printer) = setup();
    fs::write(&printer.output, "not a directory").unwrap();
    core.inject(&event(), &printer.registry, false).unwrap();
    core.tick(&printer.registry).unwrap();
    assert_eq!(core.status().unwrap()["events"][0]["state"], "failed");
    assert!(!core.tick(&printer.registry).unwrap()); // no retry loop
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    fs::remove_file(&printer.output).unwrap();
    assert!(core.retry(&event().event_id.to_string()).unwrap());
    core.tick(&printer.registry).unwrap();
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
    core.inject(&event(), &printer.registry, false).unwrap();
    let req = request(&event());
    let payload = TextPreview::default().render(&req).unwrap();
    let first = printer.deliver(&req, &payload).unwrap(); // simulated crash window
    core.tick(&printer.registry).unwrap();
    assert_eq!(printer.deliver(&req, &payload).unwrap(), first);
    assert_eq!(fs::read_dir(&printer.output).unwrap().count(), 1);
    assert_eq!(core.status().unwrap()["events"][0]["attempts"], 1);
}
#[test]
fn conflicting_event_id_is_rejected_and_fake_provider_is_optional() {
    let (_dir, mut core, printer) = setup();
    core.inject(&event(), &printer.registry, true).unwrap();
    let mut changed = event();
    changed.payload.message = "different".into();
    assert!(core.inject(&changed, &printer.registry, false).is_err());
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
        .deliver(&req, &TextPreview::default().render(&req).unwrap())
        .is_err());
    assert!(!printer.output.exists());
    req.intent.privacy = Privacy::Public;
    let payload = TextPreview::default().render(&req).unwrap();
    let receipt = printer.deliver(&req, &payload).unwrap();
    fs::write(printer.output.join(receipt.artifact.unwrap()), "damaged").unwrap();
    assert!(printer.deliver(&req, &payload).is_err());
}

#[test]
fn concurrent_workers_publish_one_job() {
    let (dir, mut core, printer) = setup();
    core.inject(&event(), &printer.registry, false).unwrap();
    let mut handles = Vec::new();
    for _ in 0..2 {
        let db = dir.path().join("neith.db");
        let output = printer.output.clone();
        handles.push(std::thread::spawn(move || {
            let mut core = Core::open(&db).unwrap();
            core.tick(&Registry::simulator(&output)).unwrap()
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
    core.tick(&printer.registry).unwrap();
    assert!(core.healthy().unwrap());
}

#[test]
fn instrument_config_parses_routes_and_rejects_mistakes() {
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("default");
    let registry = Registry::from_toml(
        r#"
        [[instrument]]
        id = "preview-48"
        channel_class = "print_public"
        driver = { kind = "text-preview", columns = 48 }
        transport = { kind = "file" }

        [[instrument]]
        id = "private-sim"
        channel_class = "print_private"
        driver = { kind = "text-preview" }
        transport = { kind = "file", path = "/tmp/elsewhere" }
        "#,
        &out,
    )
    .unwrap();
    assert_eq!(
        registry.route(ChannelClass::PrintPublic).unwrap().id,
        "preview-48"
    );
    assert_eq!(
        registry.route(ChannelClass::PrintPrivate).unwrap().id,
        "private-sim"
    );
    assert_eq!(registry.describe()[0]["driver"], "text-preview");
    let payload = registry
        .get("preview-48")
        .unwrap()
        .render(&request(&event()))
        .unwrap();
    assert!(payload.preview.lines().any(|l| l.chars().count() == 48));

    let one = |body: &str| {
        Registry::from_toml(
            &format!("[[instrument]]\nid = \"a\"\nchannel_class = \"print_public\"\n{body}"),
            &out,
        )
    };
    assert!(one("driver = { kind = \"text-preview\" }\ntransport = { kind = \"file\" }").is_ok());
    assert!(one("driver = { kind = \"laser\" }\ntransport = { kind = \"file\" }").is_err());
    assert!(one(
        "driver = { kind = \"text-preview\", colums = 40 }\ntransport = { kind = \"file\" }"
    )
    .is_err());
    assert!(one(
        "driver = { kind = \"text-preview\", columns = 4 }\ntransport = { kind = \"file\" }"
    )
    .is_err());
    assert!(one("driver = { kind = \"text-preview\" }").is_err());
    assert!(Registry::from_toml("", &out).is_err());
    let dup = "[[instrument]]\nid = \"a\"\nchannel_class = \"print_public\"\ndriver = { kind = \"text-preview\" }\ntransport = { kind = \"file\" }\n";
    assert!(Registry::from_toml(&format!("{dup}{dup}"), &out).is_err());
    assert!(Registry::from_toml(&dup.replace("id = \"a\"", "id = \"bad id\""), &out).is_err());
}

#[test]
fn missing_config_uses_simulator_and_private_routes_only_to_private_class() {
    let dir = TempDir::new().unwrap();
    let (registry, source) =
        Registry::load(&dir.path().join("absent.toml"), &dir.path().join("out")).unwrap();
    assert_eq!(source, "default");
    assert!(registry.route(ChannelClass::PrintPrivate).is_none());

    // With a private instrument configured, private events deliver there and nowhere else.
    let registry = Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"public\"\nchannel_class = \"print_public\"\ndriver = {{ kind = \"text-preview\" }}\ntransport = {{ kind = \"file\", path = \"{0}/public\" }}\n\
             [[instrument]]\nid = \"private\"\nchannel_class = \"print_private\"\ndriver = {{ kind = \"text-preview\" }}\ntransport = {{ kind = \"file\", path = \"{0}/private\" }}\n",
            dir.path().display()
        ),
        &dir.path().join("out"),
    )
    .unwrap();
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    let mut private = event();
    private.privacy = Privacy::Private;
    core.inject(&private, &registry, false).unwrap();
    assert!(core.tick(&registry).unwrap());
    let status = core.status().unwrap();
    assert_eq!(status["events"][0]["instrument"], "private");
    assert_eq!(
        status["events"][0]["decision"],
        "eligible_private_observation"
    );
    assert_eq!(fs::read_dir(dir.path().join("private")).unwrap().count(), 1);
    assert!(!dir.path().join("public").exists());
    // The public instrument refuses private content even if asked directly.
    let mut req = request(&private);
    req.intent.privacy = Privacy::Private;
    let public = registry.get("public").unwrap();
    assert!(public.deliver(&req, &public.render(&req).unwrap()).is_err());
}

#[test]
fn removed_instrument_fails_delivery_without_rerouting() {
    let (dir, mut core, printer) = setup();
    core.inject(&event(), &printer.registry, false).unwrap();
    let other = Registry::from_toml(
        "[[instrument]]\nid = \"renamed\"\nchannel_class = \"print_public\"\ndriver = { kind = \"text-preview\" }\ntransport = { kind = \"file\" }\n",
        &dir.path().join("other"),
    )
    .unwrap();
    assert!(core.tick(&other).unwrap());
    assert_eq!(core.status().unwrap()["events"][0]["state"], "failed");
    assert!(!dir.path().join("other").exists());
}

/// Golden ESC/POS output per paper profile. Set NEITH_BLESS=1 to rewrite fixtures.
#[test]
fn escpos_golden_profiles_and_file_artifacts() {
    let dir = TempDir::new().unwrap();
    let registry = Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"receipt-80\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp857\" }}\n\
             transport = {{ kind = \"file\", path = \"{}\" }}\n\
             [[instrument]]\nid = \"receipt-58\"\nchannel_class = \"print_private\"\n\
             driver = {{ kind = \"escpos\", paper = \"58mm\", codepage = \"cp857\", cut = \"none\" }}\n\
             transport = {{ kind = \"file\" }}\n",
            dir.path().join("out80").display()
        ),
        &dir.path().join("out58"),
    )
    .unwrap();
    let mut e = event();
    e.payload.message = "Neith yazıcıyı buldu. Günaydın; çay hazır, şimdi işe başlıyoruz.\n\nİkinci paragraf: “tırnak” — ve … karakterleri.".into();
    let req = request(&e);
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../scenarios/fixtures");
    for (id, name, width) in [
        ("receipt-80", "escpos-80mm", 48),
        ("receipt-58", "escpos-58mm", 32),
    ] {
        let payload = registry.get(id).unwrap().render(&req).unwrap();
        assert_eq!(payload.media_type, "application/vnd.escpos");
        assert!(payload.preview.lines().all(|l| l.chars().count() <= width));
        let (bin, txt) = (
            fixtures.join(format!("{name}.bin")),
            fixtures.join(format!("{name}.txt")),
        );
        if std::env::var_os("NEITH_BLESS").is_some() {
            fs::write(&bin, &payload.body).unwrap();
            fs::write(&txt, &payload.preview).unwrap();
        }
        assert_eq!(payload.body, fs::read(&bin).unwrap(), "{name}.bin");
        assert_eq!(
            payload.preview,
            fs::read_to_string(&txt).unwrap(),
            "{name}.txt"
        );
    }
    let instrument = registry.get("receipt-80").unwrap();
    let payload = instrument.render(&req).unwrap();
    let receipt = instrument.deliver(&req, &payload).unwrap();
    let artifact = dir.path().join("out80").join(receipt.artifact.unwrap());
    assert!(artifact.ends_with("print.bin"));
    assert_eq!(fs::read(&artifact).unwrap(), payload.body);
    assert_eq!(
        fs::read_to_string(artifact.with_file_name("preview.txt")).unwrap(),
        payload.preview
    );
    assert!(Registry::from_toml(
        "[[instrument]]\nid = \"x\"\nchannel_class = \"print_public\"\ndriver = { kind = \"escpos\", paper = \"A4\", codepage = \"cp857\" }\ntransport = { kind = \"file\" }\n",
        dir.path()
    )
    .is_err());
}

#[test]
fn device_failures_are_recorded_with_codes_and_not_retried() {
    let dir = TempDir::new().unwrap();
    let registry = Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"printer-1\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp857\" }}\n\
             transport = {{ kind = \"usb-lp\", path = \"{}\" }}\n",
            dir.path().join("lp-missing").display()
        ),
        dir.path(),
    )
    .unwrap();
    assert_eq!(registry.describe()[0]["transport"], "usb-lp");
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    assert!(core.tick(&registry).unwrap());
    let row = &core.status().unwrap()["events"][0];
    assert_eq!(row["state"], "failed");
    assert_eq!(row["last_error"], "device_missing");
    assert!(!core.tick(&registry).unwrap()); // no automatic retry loop

    // A device file that exists receives exactly the rendered ESC/POS bytes.
    let lp = dir.path().join("lp-missing");
    fs::write(&lp, b"").unwrap();
    assert!(core.retry(&event().event_id.to_string()).unwrap());
    assert!(core.tick(&registry).unwrap());
    let row = &core.status().unwrap()["events"][0];
    assert_eq!(row["state"], "delivered");
    let rendered = registry
        .get("printer-1")
        .unwrap()
        .render(&request(&event()))
        .unwrap();
    assert_eq!(fs::read(&lp).unwrap(), rendered.body);
    let db = rusqlite::Connection::open(dir.path().join("neith.db")).unwrap();
    let receipt: String = db
        .query_row("SELECT receipt FROM events", [], |r| r.get(0))
        .unwrap();
    assert!(receipt.contains("\"result\":\"submitted\""));

    let lan = "[[instrument]]\nid = \"lan\"\nchannel_class = \"print_public\"\ndriver = { kind = \"escpos\", columns = 42, codepage = \"cp437\", codepage_index = 0 }\n";
    assert!(Registry::from_toml(
        &format!("{lan}transport = {{ kind = \"tcp-raw\", host = \"192.168.1.50\" }}\n"),
        dir.path()
    )
    .is_ok());
    assert!(Registry::from_toml(
        &format!("{lan}transport = {{ kind = \"tcp-raw\", host = \"\" }}\n"),
        dir.path()
    )
    .is_err());
    assert!(Registry::from_toml(
        &format!(
            "{lan}transport = {{ kind = \"tcp-raw\", host = \"x\", write_timeout_ms = 999999 }}\n"
        ),
        dir.path()
    )
    .is_err());
}
