use neith_contracts::*;
use neith_core::{policy, Core, FakeProvider, Registry, RuntimeConfig, Verdict};
use neith_text_preview::TextPreview;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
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
fn verdict(e: &Event) -> Verdict {
    policy::evaluate(e, &RuntimeConfig::unrestricted(), chrono::Utc::now(), None)
        .unwrap()
        .verdict
}
#[test]
fn deterministic_policy_selects_and_suppresses() {
    let speak = |channel_class| Verdict::Speak { channel_class };
    let suppress = |reason| Verdict::Suppress { reason };
    let mut e = event();
    assert_eq!(verdict(&e), speak(ChannelClass::PrintPublic));
    e.privacy = Privacy::Private;
    assert_eq!(verdict(&e), speak(ChannelClass::PrintPrivate));
    e = event();
    e.urgency = Urgency::Low;
    assert_eq!(verdict(&e), suppress("low_urgency"));
    e = event();
    e.event_type = "unknown".into();
    assert_eq!(verdict(&e), suppress("unsupported_event_type"));
    e.event_type = "heartbeat.tick".into();
    assert_eq!(verdict(&e), suppress("heartbeat"));
    e.event_type = "owner.message".into();
    assert_eq!(verdict(&e), speak(ChannelClass::PrintPublic));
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
    assert_eq!(core.status(&printer.registry).unwrap()["paused"], true);
    assert_eq!(core.status(&printer.registry).unwrap()["memory_records"], 1);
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
    let status = core.status(&printer.registry).unwrap();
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
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["state"],
        "failed"
    );
    assert!(!core.tick(&printer.registry).unwrap()); // no retry loop
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    fs::remove_file(&printer.output).unwrap();
    assert!(core.retry(&event().event_id.to_string()).unwrap());
    core.tick(&printer.registry).unwrap();
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["attempts"],
        2
    );
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["state"],
        "delivered"
    );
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
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["attempts"],
        1
    );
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
    assert_eq!(core.status(&printer.registry).unwrap()["memory_records"], 1);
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
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["attempts"],
        1
    );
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
    let status = core.status(&registry).unwrap();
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
    assert_eq!(
        core.status(&printer.registry).unwrap()["events"][0]["state"],
        "failed"
    );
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
fn device_failures_are_recorded_with_codes_and_not_retried_when_backoff_is_empty() {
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
    core.set_retry_backoff(vec![]);
    core.set_delivery(&registry, "printer-1", true).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    assert!(core.tick(&registry).unwrap());
    let row = &core.status(&registry).unwrap()["events"][0];
    assert_eq!(row["state"], "failed");
    assert_eq!(row["last_error"], "device_missing");
    assert!(!core.tick(&registry).unwrap()); // no automatic retry loop

    // A device file that exists receives exactly the rendered ESC/POS bytes.
    let lp = dir.path().join("lp-missing");
    fs::write(&lp, b"").unwrap();
    assert!(core.retry(&event().event_id.to_string()).unwrap());
    assert!(core.tick(&registry).unwrap());
    let row = &core.status(&registry).unwrap()["events"][0];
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
    assert!(Registry::from_toml(
        &format!("{lan}transport = {{ kind = \"tcp-raw\", host = \"x\", preflight = false, status_timeout_ms = 100 }}\n"),
        dir.path()
    )
    .is_ok());
    assert!(Registry::from_toml(
        &format!(
            "{lan}transport = {{ kind = \"tcp-raw\", host = \"x\", status_timeout_ms = 10001 }}\n"
        ),
        dir.path()
    )
    .is_err());
}

// ---- M1-05: crash-safe dispatch, dead letter, replay, bounded retry ----

fn row(core: &Core, registry: &Registry, i: usize) -> serde_json::Value {
    core.status(registry).unwrap()["events"][i].clone()
}
fn artifacts(output: &Path) -> Vec<String> {
    fs::read_dir(output)
        .map(|d| {
            d.map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}
fn usb_missing(dir: &Path) -> Registry {
    Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"printer-1\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp437\" }}\n\
             transport = {{ kind = \"usb-lp\", path = \"{}\" }}\n",
            dir.join("lp-missing").display()
        ),
        dir,
    )
    .unwrap()
}
fn tcp_registry(port: u16, dir: &Path) -> Registry {
    Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"printer-1\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"escpos\", paper = \"80mm\", codepage = \"cp437\", codepage_index = 0 }}\n\
             transport = {{ kind = \"tcp-raw\", host = \"127.0.0.1\", port = {port}, write_timeout_ms = 1000, status_timeout_ms = 500 }}\n"
        ),
        dir,
    )
    .unwrap()
}

/// A fake LAN printer: answers `DLE EOT n` from the shared reply and reports, per
/// connection, every other byte it received (the job body).
fn status_responder(reply: Arc<Mutex<[u8; 4]>>) -> (u16, mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut body = Vec::new();
            // The transport asks DLE EOT 1..4 strictly in turn, then sends the body.
            let answered = (1..=4u8).all(|n| {
                let mut q = [0u8; 3];
                s.read_exact(&mut q).is_ok()
                    && q == [0x10, 0x04, n]
                    && s.write_all(&[reply.lock().unwrap()[n as usize - 1]])
                        .is_ok()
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
fn crash_between_claim_and_complete_dead_letters_and_replays_once() {
    let (dir, mut core, printer) = setup();
    let id = event().event_id.to_string();
    core.inject(&event(), &printer.registry, false).unwrap();
    let claim = core.claim(&printer.registry).unwrap().unwrap();
    assert_eq!(claim.attempt, 1);
    // The worker dies after committing its intent and before (or during) the send.
    drop(claim);
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(row(&core, &printer.registry, 0)["state"], "dispatching");
    assert!(row(&core, &printer.registry, 0)["dispatch_started"].is_string());
    assert!(!core.tick(&printer.registry).unwrap()); // never resent automatically
    assert!(artifacts(&printer.output).is_empty());
    assert_eq!(core.recover().unwrap(), 1);
    let r = row(&core, &printer.registry, 0);
    assert_eq!(r["state"], "dead_letter");
    assert_eq!(r["attempts"], 1);
    assert_eq!(r["last_error"], "in_doubt");
    assert!(r["dispatch_started"].is_null());
    assert!(!core.tick(&printer.registry).unwrap());
    assert!(artifacts(&printer.output).is_empty());
    let delivery_id = core.replay(&id).unwrap().unwrap();
    assert_ne!(delivery_id, event().event_id);
    assert!(core.tick(&printer.registry).unwrap());
    let r = row(&core, &printer.registry, 0);
    assert_eq!(r["state"], "delivered");
    assert_eq!(r["attempts"], 2);
    let names = artifacts(&printer.output);
    assert_eq!(names.len(), 1);
    assert!(names[0].ends_with(&delivery_id.to_string()));
    let receipt: DeliveryReceipt = serde_json::from_slice(
        &fs::read(printer.output.join(&names[0]).join("receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.delivery_id, delivery_id);
    assert_eq!(receipt.event_id, event().event_id);
    assert_eq!(core.recover().unwrap(), 0);
    let fresh = TempDir::new().unwrap();
    assert_eq!(
        Core::open(&fresh.path().join("neith.db"))
            .unwrap()
            .recover()
            .unwrap(),
        0
    );
}

#[test]
fn complete_after_recovery_is_a_no_op() {
    let (dir, mut core, printer) = setup();
    core.inject(&event(), &printer.registry, false).unwrap();
    let claim = core.claim(&printer.registry).unwrap().unwrap();
    // A second process recovers while the first is still sending.
    let mut other = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(other.recover().unwrap(), 1);
    let receipt = printer.deliver(&claim.request, &claim.payload).unwrap();
    core.complete(claim, Ok(receipt)).unwrap();
    let r = row(&core, &printer.registry, 0);
    assert_eq!(r["state"], "dead_letter");
    assert_eq!(r["attempts"], 1);
    assert_eq!(r["last_error"], "in_doubt");
}

#[test]
fn pre_byte_failures_retry_with_bounded_backoff() {
    let dir = TempDir::new().unwrap();
    let registry = usb_missing(dir.path());
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    core.set_retry_backoff(vec![Duration::ZERO, Duration::ZERO]);
    core.set_delivery(&registry, "printer-1", true).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    for n in 1..=3 {
        assert!(core.tick(&registry).unwrap());
        let r = row(&core, &registry, 0);
        assert_eq!(r["attempts"], n);
        assert_eq!(r["last_error"], "device_missing");
        assert_eq!(r["state"], if n < 3 { "pending" } else { "failed" });
    }
    assert!(!core.tick(&registry).unwrap());
    assert_eq!(row(&core, &registry, 0)["attempts"], 3);

    let dir = TempDir::new().unwrap();
    let registry = usb_missing(dir.path());
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    core.set_retry_backoff(vec![Duration::from_secs(3600)]);
    core.set_delivery(&registry, "printer-1", true).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    assert!(core.tick(&registry).unwrap());
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "pending");
    assert!(r["next_attempt_at"].as_i64().unwrap() > chrono::Utc::now().timestamp() + 3000);
    assert!(!core.tick(&registry).unwrap()); // not due yet
    assert_eq!(row(&core, &registry, 0)["attempts"], 1);
}

#[test]
fn post_byte_failure_is_terminal_even_with_backoff() {
    // A real write_timeout cannot be provoked through Core: event messages are at
    // most 2048 bytes and loopback buffers absorb far more (ADR 004). The transport
    // test covers the stall; this one covers Core's classification of the code.
    let dir = TempDir::new().unwrap();
    let registry = tcp_registry(9, dir.path());
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    core.set_retry_backoff(vec![Duration::ZERO, Duration::ZERO]);
    core.set_delivery(&registry, "printer-1", true).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    let claim = core.claim(&registry).unwrap().unwrap();
    core.complete(claim, Err("write_timeout")).unwrap();
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "failed");
    assert_eq!(r["attempts"], 1);
    assert_eq!(r["last_error"], "write_timeout");
    assert!(!core.tick(&registry).unwrap());
}

#[test]
fn preflight_blocks_the_send_until_the_printer_recovers() {
    let dir = TempDir::new().unwrap();
    let reply = Arc::new(Mutex::new([0x16, 0x16, 0x12, 0x12])); // cover open
    let (port, bodies) = status_responder(reply.clone());
    let registry = tcp_registry(port, dir.path());
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    core.set_retry_backoff(vec![Duration::ZERO]);
    core.set_delivery(&registry, "printer-1", true).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    assert!(core.tick(&registry).unwrap());
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "pending");
    assert_eq!(r["last_error"], "cover_open");
    assert!(r["next_attempt_at"].is_i64());
    let wait = Duration::from_secs(5);
    assert!(bodies.recv_timeout(wait).unwrap().is_empty());
    *reply.lock().unwrap() = [0x16, 0x12, 0x12, 0x12];
    assert!(core.tick(&registry).unwrap());
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "delivered");
    assert_eq!(r["attempts"], 2);
    let rendered = registry
        .get("printer-1")
        .unwrap()
        .render(&request(&event()))
        .unwrap();
    assert_eq!(bodies.recv_timeout(wait).unwrap(), rendered.body);
    assert!(bodies.recv_timeout(Duration::from_millis(300)).is_err());
    assert!(!core.tick(&registry).unwrap());
}

// ---- M1-08: read-only probe (`machinectl probe <id>`) ----

#[test]
fn probe_reports_device_status_without_printing_or_a_database() {
    let dir = TempDir::new().unwrap();
    let reply = Arc::new(Mutex::new([0x16, 0x12, 0x12, 0x12]));
    let (port, bodies) = status_responder(reply.clone());
    let registry = tcp_registry(port, dir.path());
    let printer = registry.get("printer-1").unwrap();
    let wait = Duration::from_secs(5);

    let report = printer.probe_report().unwrap();
    assert_eq!(report["action"], "probe");
    assert_eq!(report["instrument"], "printer-1");
    assert_eq!(report["transport"], "tcp-raw");
    assert_eq!(report["ready"], true);
    assert!(report["code"].is_null());
    assert_eq!(report["detail"]["bytes"], "16121212");
    assert!(bodies.recv_timeout(wait).unwrap().is_empty());

    *reply.lock().unwrap() = [0x16, 0x12, 0x12, 0x72]; // paper out
    let status = printer.probe().unwrap();
    assert!(!status.ready);
    assert_eq!(status.code, Some("paper_out"));
    assert_eq!(status.detail["flags"]["paper_out"], true);
    assert!(bodies.recv_timeout(wait).unwrap().is_empty());
    assert!(registry.get("printer-2").is_none());

    let report = usb_missing(dir.path())
        .get("printer-1")
        .unwrap()
        .probe_report()
        .unwrap();
    assert_eq!(report["transport"], "usb-lp");
    assert_eq!(report["code"], "device_missing");

    // The simulator's output directory does not exist until the first delivery.
    let sim = Registry::simulator(&dir.path().join("output"));
    let status = sim.get("simulated-printer-1").unwrap().probe().unwrap();
    assert_eq!(status.code, Some("output_missing"));
    fs::create_dir(dir.path().join("output")).unwrap();
    assert!(
        sim.get("simulated-printer-1")
            .unwrap()
            .probe()
            .unwrap()
            .ready
    );
    // Nothing above opened or created a database.
    assert!(fs::read_dir(dir.path()).unwrap().all(|e| !e
        .unwrap()
        .file_name()
        .to_string_lossy()
        .contains(".db")));
}

#[test]
fn replay_and_retry_follow_the_state_rules() {
    let (dir, mut core, printer) = setup();
    let id = event().event_id.to_string();
    let mut private = event();
    private.event_id = uuid::Uuid::new_v4();
    private.privacy = Privacy::Private;
    core.inject(&private, &printer.registry, false).unwrap();
    assert!(core
        .replay(&private.event_id.to_string())
        .unwrap()
        .is_none()); // suppressed
    core.pause(true).unwrap();
    core.inject(&event(), &printer.registry, false).unwrap();
    assert!(core.replay(&id).unwrap().is_none()); // pending
    core.pause(false).unwrap();
    assert!(core.tick(&printer.registry).unwrap());
    assert_eq!(row(&core, &printer.registry, 1)["state"], "delivered");
    let replayed = core.replay(&id).unwrap().unwrap();
    assert_eq!(row(&core, &printer.registry, 1)["state"], "pending");
    assert!(core.tick(&printer.registry).unwrap());
    let names = artifacts(&printer.output);
    assert_eq!(names.len(), 2);
    assert!(names.iter().any(|n| n.ends_with(&replayed.to_string())));
    assert_eq!(row(&core, &printer.registry, 1)["attempts"], 2);
    // retry is only for `failed`; an in-doubt job needs an explicit replay.
    assert!(core.replay(&id).unwrap().is_some());
    let claim = core.claim(&printer.registry).unwrap().unwrap();
    drop(claim);
    let mut restarted = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(restarted.recover().unwrap(), 1);
    assert!(!restarted.retry(&id).unwrap());
    assert_eq!(
        row(&restarted, &printer.registry, 1)["state"],
        "dead_letter"
    );
    assert!(restarted.replay("not-an-event").unwrap().is_none());
}

#[test]
fn schema_one_database_migrates_to_the_current_schema() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    let output = dir.path().join("output");
    let e = event();
    let req = request(&e);
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch(include_str!("../migrations/001_initial.sql"))
            .unwrap();
        let receipt = DeliveryReceipt {
            event_id: e.event_id,
            delivery_id: e.event_id,
            adapter_id: "simulated-printer-1".into(),
            started_at: chrono::Utc::now(),
            completed_at: chrono::Utc::now(),
            result: AckLevel::Stored,
            artifact: Some("x".into()),
            detail: None,
        };
        let attempt = DeliveryAttempt {
            event_id: e.event_id,
            delivery_id: e.event_id,
            adapter_id: "simulated-printer-1".into(),
            started_at: receipt.started_at,
            completed_at: receipt.completed_at,
            result: "delivered".into(),
            error_code: None,
        };
        let memory = MemoryRecord {
            event_id: e.event_id,
            observed_at: chrono::Utc::now(),
            kind: "witness_recorded".into(),
        };
        db.execute(
            "INSERT INTO events(event_id,body,state,decision,instrument,request,receipt) VALUES (?1,?2,'delivered','eligible_public_observation','simulated-printer-1',?3,?4)",
            rusqlite::params![
                e.event_id.to_string(),
                serde_json::to_string(&e).unwrap(),
                serde_json::to_string(&req).unwrap(),
                serde_json::to_string(&receipt).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO attempts(event_id,body) VALUES (?1,?2)",
            rusqlite::params![
                e.event_id.to_string(),
                serde_json::to_string(&attempt).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO memory VALUES (?1,?2)",
            rusqlite::params![
                e.event_id.to_string(),
                serde_json::to_string(&memory).unwrap()
            ],
        )
        .unwrap();
    }
    let mut core = Core::open(&path).unwrap();
    assert!(core.foreign_keys_enabled().unwrap());
    let status = core.status(&Registry::simulator(&output)).unwrap();
    assert_eq!(status["memory_records"], 1);
    assert_eq!(status["events"][0]["state"], "delivered");
    assert_eq!(status["events"][0]["attempts"], 1);
    assert!(status["events"][0]["next_attempt_at"].is_null());
    let registry = Registry::simulator(&output);
    let mut next = event();
    next.event_id = uuid::Uuid::new_v4();
    assert!(core.inject(&next, &registry, false).unwrap());
    assert!(core.tick(&registry).unwrap());
    let status = core.status(&Registry::simulator(&output)).unwrap();
    assert_eq!(status["events"][1]["state"], "delivered");
    assert_eq!(status["memory_records"], 2);
    assert_eq!(artifacts(&output).len(), 1);
    drop(core);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        neith_core::SCHEMA_VERSION
    );
    let (body, receipt): (String, String) = db
        .query_row(
            "SELECT body,receipt FROM events WHERE event_id=?1",
            [e.event_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Event>(&body).unwrap(), e);
    assert!(receipt.contains("simulated-printer-1"));
    assert_eq!(
        db.query_row("SELECT count(*) FROM attempts", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    // Opening again is a no-op on the current schema.
    drop(db);
    assert!(Core::open(&path).is_ok());
}

// ---- M1-06/M1-07: delivery gate, budgets, audit ----

const HEALTHY: [u8; 4] = [0x16, 0x12, 0x12, 0x12];

fn new_event() -> Event {
    let mut e = event();
    e.event_id = uuid::Uuid::new_v4();
    e
}
fn limited(dir: &Path, transport: &str, limits: &str) -> Registry {
    Registry::from_toml(
        &format!(
            "[[instrument]]\nid = \"inst\"\nchannel_class = \"print_public\"\n\
             driver = {{ kind = \"text-preview\" }}\ntransport = {transport}\nlimits = {{ {limits} }}\n"
        ),
        &dir.join("output"),
    )
    .unwrap()
}
fn budget_of(core: &Core, registry: &Registry) -> serde_json::Value {
    core.status(registry).unwrap()["instruments"][0]["budget"].clone()
}

#[test]
fn physical_instrument_stays_silent_until_delivery_is_enabled() {
    let dir = TempDir::new().unwrap();
    let (port, bodies) = status_responder(Arc::new(Mutex::new(HEALTHY)));
    let registry = tcp_registry(port, dir.path());
    let db = dir.path().join("neith.db");
    let mut core = Core::open(&db).unwrap();
    core.inject(&event(), &registry, false).unwrap();
    assert!(!core.tick(&registry).unwrap());
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "pending");
    assert_eq!(r["waiting"], "delivery_disabled");
    assert_eq!(r["attempts"], 0);
    let status = core.status(&registry).unwrap();
    let inst = &status["instruments"][0];
    assert_eq!(inst["id"], "printer-1");
    assert_eq!(inst["physical"], true);
    assert_eq!(inst["delivery_enabled"], false);
    assert_eq!(inst["budget"]["per_hour"], 10);
    assert_eq!(inst["budget"]["per_day"], 40);
    assert_eq!(inst["budget"]["used_hour"], 0);
    assert!(inst["budget"]["next_slot_at"].is_null());
    drop(core);
    let mut core = Core::open(&db).unwrap();
    assert!(!core.tick(&registry).unwrap());
    assert!(bodies.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(row(&core, &registry, 0)["waiting"], "delivery_disabled");
    assert_eq!(core.delivery(&registry).unwrap()[0]["source"], "default");

    core.set_delivery(&registry, "printer-1", true).unwrap();
    let gate = &core.delivery(&registry).unwrap()[0];
    assert_eq!(gate["delivery_enabled"], true);
    assert_eq!(gate["source"], "setting");
    assert!(core.tick(&registry).unwrap());
    let r = row(&core, &registry, 0);
    assert_eq!(r["state"], "delivered");
    assert!(r["waiting"].is_null());
    let rendered = registry
        .get("printer-1")
        .unwrap()
        .render(&request(&event()))
        .unwrap();
    assert_eq!(
        bodies.recv_timeout(Duration::from_secs(5)).unwrap(),
        rendered.body
    );
    assert!(!core.tick(&registry).unwrap());
    assert!(bodies.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(budget_of(&core, &registry)["used_hour"], 1);
    let audit = core.audit(50).unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["action"], "delivery_enabled");
    assert_eq!(audit[0]["instrument"], "printer-1");
}

#[test]
fn pause_overrides_the_gate_and_disable_holds_the_next_claim() {
    let (_dir, mut core, printer) = setup();
    let reg = &printer.registry;
    let gate = &core.delivery(reg).unwrap()[0];
    assert_eq!(gate["physical"], false);
    assert_eq!(gate["delivery_enabled"], true); // simulators default to enabled
    assert!(core.set_delivery(reg, "printer-9", true).is_err());
    core.set_delivery(reg, "simulated-printer-1", true).unwrap();
    core.pause(true).unwrap();
    core.inject(&event(), reg, false).unwrap();
    assert!(!core.tick(reg).unwrap());
    assert_eq!(row(&core, reg, 0)["waiting"], "paused");
    core.pause(false).unwrap();
    core.set_delivery(reg, "simulated-printer-1", false)
        .unwrap();
    assert!(!core.tick(reg).unwrap());
    assert_eq!(row(&core, reg, 0)["waiting"], "delivery_disabled");
    assert_eq!(row(&core, reg, 0)["attempts"], 0);
    assert!(artifacts(&printer.output).is_empty());
    core.set_delivery(reg, "simulated-printer-1", true).unwrap();
    // Disabling while a job is dispatching does not abort it.
    let claim = core.claim(reg).unwrap().unwrap();
    core.set_delivery(reg, "simulated-printer-1", false)
        .unwrap();
    let receipt = printer.deliver(&claim.request, &claim.payload).unwrap();
    core.complete(claim, Ok(receipt)).unwrap();
    assert_eq!(row(&core, reg, 0)["state"], "delivered");
    let actions: Vec<_> = core
        .audit(50)
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        actions,
        [
            "delivery_enabled",
            "pause",
            "resume",
            "delivery_disabled",
            "delivery_enabled",
            "delivery_disabled"
        ]
    );
    assert_eq!(core.audit(2).unwrap()[1]["action"], "delivery_disabled");
}

#[test]
fn hourly_and_daily_budgets_hold_jobs_until_the_window_moves() {
    let dir = TempDir::new().unwrap();
    let reg = limited(
        dir.path(),
        "{ kind = \"file\" }",
        "per_hour = 2, per_day = 4",
    );
    let output = dir.path().join("output");
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    let events: Vec<Event> = (0..3).map(|_| new_event()).collect();
    for e in &events {
        core.inject(e, &reg, false).unwrap();
    }
    let start = chrono::Utc::now().timestamp();
    assert!(core.tick(&reg).unwrap());
    assert!(core.tick(&reg).unwrap());
    assert!(!core.tick(&reg).unwrap());
    let r = row(&core, &reg, 2);
    assert_eq!(r["state"], "pending");
    assert_eq!(r["waiting"], "budget_hour");
    assert_eq!(r["attempts"], 0);
    let b = budget_of(&core, &reg);
    assert_eq!(b["used_hour"], 2);
    assert_eq!(b["used_day"], 2);
    let slot = b["next_slot_at"].as_i64().unwrap();
    assert!((start + 3599..=start + 3602).contains(&slot), "{slot}");
    // A replay obeys the same budget.
    core.replay(&events[0].event_id.to_string())
        .unwrap()
        .unwrap();
    assert!(!core.tick(&reg).unwrap());
    assert_eq!(row(&core, &reg, 0)["waiting"], "budget_hour");
    assert_eq!(artifacts(&output).len(), 2);

    core.set_clock_offset(chrono::TimeDelta::seconds(3_601));
    assert!(core.tick(&reg).unwrap());
    assert!(core.tick(&reg).unwrap());
    assert!(!core.tick(&reg).unwrap());
    assert_eq!(row(&core, &reg, 0)["state"], "delivered");
    assert_eq!(row(&core, &reg, 2)["state"], "delivered");
    assert_eq!(artifacts(&output).len(), 4);

    let late = new_event();
    core.inject(&late, &reg, false).unwrap();
    assert!(!core.tick(&reg).unwrap());
    assert_eq!(row(&core, &reg, 3)["waiting"], "budget_day");
    let b = budget_of(&core, &reg);
    assert_eq!(b["used_day"], 4);
    let slot = b["next_slot_at"].as_i64().unwrap();
    assert!((start + 86_399..=start + 86_402).contains(&slot), "{slot}");
    core.set_clock_offset(chrono::TimeDelta::seconds(86_405));
    assert!(core.tick(&reg).unwrap());
    assert_eq!(row(&core, &reg, 3)["state"], "delivered");
    assert_eq!(budget_of(&core, &reg)["used_day"], 3);
    assert_eq!(artifacts(&output).len(), 5);
}

#[test]
fn only_attempts_that_may_have_printed_consume_budget() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("neith.db");
    let reg = limited(
        dir.path(),
        &format!(
            "{{ kind = \"usb-lp\", path = \"{}\" }}",
            dir.path().join("lp-missing").display()
        ),
        "per_hour = 2, per_day = 10",
    );
    let mut core = Core::open(&db).unwrap();
    core.set_retry_backoff(vec![]);
    core.set_delivery(&reg, "inst", true).unwrap();
    let e: Vec<Event> = (0..4).map(|_| new_event()).collect();
    // Pre-byte failures (`device_missing`) are free, however often they happen.
    core.inject(&e[0], &reg, false).unwrap();
    assert!(core.tick(&reg).unwrap());
    assert!(core.retry(&e[0].event_id.to_string()).unwrap());
    assert!(core.tick(&reg).unwrap());
    assert_eq!(row(&core, &reg, 0)["attempts"], 2);
    assert_eq!(row(&core, &reg, 0)["last_error"], "device_missing");
    assert_eq!(budget_of(&core, &reg)["used_hour"], 0);
    // A post-byte failure counts.
    core.inject(&e[1], &reg, false).unwrap();
    let claim = core.claim(&reg).unwrap().unwrap();
    core.complete(claim, Err("write_timeout")).unwrap();
    assert_eq!(budget_of(&core, &reg)["used_hour"], 1);
    // An in-doubt dead letter counts.
    core.inject(&e[2], &reg, false).unwrap();
    drop(core.claim(&reg).unwrap().unwrap());
    drop(core);
    let mut core = Core::open(&db).unwrap();
    assert_eq!(core.recover().unwrap(), 1);
    let b = budget_of(&core, &reg);
    assert_eq!(b["used_hour"], 2);
    assert!(b["next_slot_at"].is_i64());
    core.inject(&e[3], &reg, false).unwrap();
    assert!(!core.tick(&reg).unwrap());
    let r = row(&core, &reg, 3);
    assert_eq!(r["waiting"], "budget_hour");
    assert_eq!(r["attempts"], 0);
}

#[test]
fn schema_two_database_migrates_to_current_and_a_newer_one_is_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("neith.db");
    let output = dir.path().join("output");
    let e = event();
    {
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        db.execute_batch(include_str!("../migrations/001_initial.sql"))
            .unwrap();
        db.execute_batch(include_str!("../migrations/002_dispatch.sql"))
            .unwrap();
        db.execute(
            "INSERT INTO events(event_id,body,state,decision,instrument,request) VALUES (?1,?2,'failed','eligible_public_observation','simulated-printer-1',?3)",
            rusqlite::params![
                e.event_id.to_string(),
                serde_json::to_string(&e).unwrap(),
                serde_json::to_string(&request(&e)).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO memory VALUES (?1,'{}')",
            [e.event_id.to_string()],
        )
        .unwrap();
    }
    let mut core = Core::open(&path).unwrap();
    let registry = Registry::simulator(&output);
    assert_eq!(row(&core, &registry, 0)["state"], "failed");
    assert_eq!(core.status(&registry).unwrap()["memory_records"], 1);
    assert!(core.audit(50).unwrap().is_empty());
    assert!(core.retry(&e.event_id.to_string()).unwrap());
    assert!(core.tick(&registry).unwrap());
    assert_eq!(row(&core, &registry, 0)["state"], "delivered");
    drop(core);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        neith_core::SCHEMA_VERSION
    );
    let newer = neith_core::SCHEMA_VERSION + 1;
    db.execute_batch(&format!("PRAGMA user_version={newer};"))
        .unwrap();
    assert!(Core::open(&path).is_err());
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        newer
    );
}

#[test]
fn duplicates_and_operator_actions_are_audited_without_content() {
    let (dir, mut core, printer) = setup();
    let reg = &printer.registry;
    let mut e = event();
    e.payload.message = "AUDIT-SENTINEL-MESSAGE".into();
    let id = e.event_id.to_string();
    assert!(core.inject(&e, reg, false).unwrap());
    assert!(!core.inject(&e, reg, false).unwrap());
    assert!(!core.inject(&e, reg, false).unwrap());
    let mut conflict = e.clone();
    conflict.payload.message = "different".into();
    assert!(core.inject(&conflict, reg, false).is_err());
    let dups = core
        .audit(50)
        .unwrap()
        .into_iter()
        .filter(|a| a["action"] == "suppressed_duplicate" && a["event_id"] == id.as_str())
        .count();
    assert_eq!(dups, 2);
    assert_eq!(core.audit(50).unwrap().len(), 2);
    assert!(core.tick(reg).unwrap());
    let delivery_id = core.replay(&id).unwrap().unwrap();
    drop(core.claim(reg).unwrap().unwrap());
    drop(core);
    let mut core = Core::open(&dir.path().join("neith.db")).unwrap();
    assert_eq!(core.recover().unwrap(), 1);
    let audit = core.audit(50).unwrap();
    let replay = audit.iter().find(|a| a["action"] == "replay").unwrap();
    assert_eq!(replay["detail"], delivery_id.to_string());
    assert_eq!(replay["instrument"], "simulated-printer-1");
    let dead = audit.iter().find(|a| a["action"] == "dead_letter").unwrap();
    assert_eq!(dead["event_id"], id.as_str());
    assert_eq!(dead["detail"], "in_doubt");
    assert!(!serde_json::to_string(&audit).unwrap().contains("SENTINEL"));
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("neith.db")).unwrap();
    let leaked: i64 = db
        .query_row(
            "SELECT count(*) FROM audit WHERE coalesce(detail,'')||action||coalesce(event_id,'')||coalesce(instrument,'') LIKE '%SENTINEL%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leaked, 0);
}

#[test]
fn limits_config_is_validated_and_described() {
    let dir = TempDir::new().unwrap();
    let file = "{ kind = \"file\" }";
    let usb = "{ kind = \"usb-lp\", path = \"/dev/null-lp\" }";
    let parse = |transport: &str, limits: Option<&str>| {
        Registry::from_toml(
            &format!(
                "[[instrument]]\nid = \"a\"\nchannel_class = \"print_public\"\n\
                 driver = {{ kind = \"text-preview\" }}\ntransport = {transport}\n{}",
                limits
                    .map(|l| format!("limits = {{ {l} }}\n"))
                    .unwrap_or_default()
            ),
            dir.path(),
        )
    };
    let described = |r: Registry| r.describe()[0].clone();
    let sim = described(parse(file, None).unwrap());
    assert_eq!(sim["physical"], false);
    assert!(sim["limits"].is_null());
    let phys = described(parse(usb, None).unwrap());
    assert_eq!(phys["physical"], true);
    assert_eq!(phys["limits"]["per_hour"], 10);
    assert_eq!(phys["limits"]["per_day"], 40);
    let custom = described(parse(usb, Some("per_hour = 3, per_day = 5")).unwrap());
    assert_eq!(custom["limits"]["per_hour"], 3);
    assert_eq!(custom["limits"]["per_day"], 5);
    assert!(parse(file, Some("per_hour = 1000, per_day = 1000")).is_ok());
    for bad in [
        "per_hour = 0, per_day = 5",
        "per_hour = 5, per_day = 1001",
        "per_hour = 6, per_day = 5",
        "per_hour = -1, per_day = 5",
        "per_hour = 5",
        "per_hour = 1, per_day = 5, per_minute = 1",
    ] {
        assert!(parse(file, Some(bad)).is_err(), "{bad}");
    }
}
