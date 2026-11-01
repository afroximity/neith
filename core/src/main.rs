use anyhow::{bail, ensure, Result};
use neith_contracts::Event;
use neith_core::{
    weather::WeatherWorker, CallDefaults, Core, Lane, Registry, RuntimeConfig, SCHEMA_VERSION,
};
use serde_json::json;
use std::{
    env,
    io::Read,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");
    if command == "help" {
        println!("machinectl run | inject <json-file|-> | status | instruments | probe <instrument-id> | pause | resume | retry <event-id> | replay <event-id> | explain <event-id> | delivery [enable|disable <instrument-id>] | audit [N] | health");
        println!("machinectl dashboard   (owner page on 0.0.0.0:8080; Compose publishes it on 127.0.0.1:8080 only)");
        println!("machinectl provider usage [--since <hours>] | memory [--kind <kind>] [N]");
        println!("machinectl call <instrument-id> \"<text>\" [--urgent] [--wait <seconds>]   (owner call; quiet hours allow --urgent only; output has no text)");
        println!("machinectl jobs [list [all|active|done|cancelled|missed] | cancel <job-id> | add <json|->]   (owner reminders and recurring jobs; list shows titles, never notes)");
        println!("machinectl tools | tools call <name> '<args-json>'   (the model's tools, ADR 015; call prints the result to the owner, never to logs)");
        println!("machinectl recordings [N] | recordings delete <recording-id>|--all   (phone recordings: metadata only; delete removes audio and transcript)");
        println!("machinectl scenario run <file.yaml> [--preview] | scenario replay <name> | demo printer [--preview] [--wait <seconds>]");
        println!("machinectl simulate week <scenario.yaml> [--report <path>]   (throwaway database under TMPDIR, fake provider, file simulator)");
        println!("  --preview renders without storing or sending and prints the message text (owner command; status and logs never show it)");
        return Ok(());
    }
    if command == "probe" {
        // Device status only, no database: works beside a running worker. Exit 0
        // even when not ready; the JSON is the report.
        ensure!(args.len() == 2, "invalid command arguments");
        let output = env::var("NEITH_OUTPUT").unwrap_or_else(|_| "var/output".into());
        let config =
            env::var("NEITH_INSTRUMENTS").unwrap_or_else(|_| "config/instruments.toml".into());
        let (registry, _) = Registry::load(&PathBuf::from(config), &PathBuf::from(output))?;
        let instrument = registry
            .get(&args[1])
            .ok_or_else(|| anyhow::anyhow!("unknown instrument ID"))?;
        println!("{}", instrument.probe_report()?);
        return Ok(());
    }
    if command == "simulate" {
        // Never opens `NEITH_DB`, the instrument config or the provider: the
        // simulation brings its own (M2-08). Non-zero exit when a criterion fails.
        ensure!(
            neith_core::simulate::command(&args)?,
            "simulation failed an exit criterion"
        );
        return Ok(());
    }
    let arguments_ok = match command {
        "inject" | "retry" | "replay" | "explain" => args.len() == 2,
        // Subcommands and flags are checked by `neith_core::demo::command`.
        "scenario" | "demo" => (2..=5).contains(&args.len()),
        "delivery" => matches!(args.len(), 1 | 3),
        "audit" => matches!(args.len(), 1 | 2),
        "provider" => matches!(args.len(), 2 | 4),
        // Flags are checked by `neith_core::call::parse_args`.
        "call" => (3..=6).contains(&args.len()),
        "memory" => (1..=4).contains(&args.len()),
        "recordings" => (1..=3).contains(&args.len()),
        // Subcommands are checked by `neith_core::jobs::command`.
        "jobs" => (1..=3).contains(&args.len()),
        "tools" => matches!(args.len(), 1 | 4),
        _ => args.len() == 1,
    };
    ensure!(arguments_ok, "invalid command arguments");
    let db = PathBuf::from(env::var("NEITH_DB").unwrap_or_else(|_| "var/state/neith.db".into()));
    let output = PathBuf::from(env::var("NEITH_OUTPUT").unwrap_or_else(|_| "var/output".into()));
    let config = PathBuf::from(
        env::var("NEITH_INSTRUMENTS").unwrap_or_else(|_| "config/instruments.toml".into()),
    );
    let (mut runtime, runtime_source) = RuntimeConfig::load(&PathBuf::from(
        env::var("NEITH_CONFIG").unwrap_or_else(|_| "config/neith.toml".into()),
    ))?;
    // Call voice defaults (`[telephony] atmosphere`, `engine`) for speech drivers.
    let call_defaults = CallDefaults {
        atmosphere: runtime.telephony.atmosphere.clone(),
        engine: runtime.telephony.engine.clone(),
    };
    let (registry, config_source) = Registry::load_with(&config, &output, &call_defaults)?;
    if command == "instruments" {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"config": config_source, "instruments": registry.describe()})
            )?
        );
        return Ok(());
    }
    // `NEITH_PROVIDER` (when non-empty) overrides `[provider] connector`.
    runtime.override_connector(env::var("NEITH_PROVIDER").ok().as_deref())?;
    let provider = runtime.provider.connector.clone();
    if matches!(command, "scenario" | "demo") {
        // Before `Core::open`: `--preview` must not create or touch the database.
        return neith_core::demo::command(&args, &registry, provider == "fake", &db, &runtime);
    }
    let schedule = runtime.describe();
    let socket = runtime.provider.socket.clone();
    let http_provider = runtime.provider.clone();
    let timezone = runtime.timezone.name().to_owned();
    let call_runtime = runtime.clone();
    let inbound_runtime = runtime.clone();
    let recordings =
        PathBuf::from(env::var("NEITH_RECORDINGS").unwrap_or_else(|_| "var/recordings".into()));
    let mut core = Core::open_with(&db, runtime)?;
    core.set_recordings_dir(recordings.clone());
    match command {
        "run" => {
            let http = match (&http_provider.base_url, &http_provider.model) {
                (Some(base_url), Some(model)) => {
                    let mut c = neith_providers::OpenAiCompatibleConfig::new(base_url, model);
                    c.api_key_env = http_provider.api_key_env.clone();
                    Some(c)
                }
                _ => None,
            };
            let connector = neith_providers::build_connector(&provider, &socket, http.as_ref())
                .map_err(|e| anyhow::anyhow!("provider connector: {e}"))?;
            // Coordinates are never logged; missing ones disable weather.
            let mut weather = WeatherWorker::from_env(&db, &timezone)?;
            println!(
                "{}",
                json!({"action":"started","schema_version":SCHEMA_VERSION,"provider":provider,"instrument_config":config_source,
                       "runtime_config":runtime_source,"schedule":schedule,"weather":weather.is_some()})
            );
            // Exactly one `run` worker per database: jobs left `dispatching` by a
            // dead worker become dead letters here, never automatic resends.
            core.recover()?;
            // Call jobs run on their own thread and connection (ADR 010): a call
            // can take minutes, and printers must not wait for it. Claims stay
            // single per row (immediate transactions); `recover` above ran first.
            let registry = Arc::new(registry);
            let call_worker = if registry.iter().any(|i| i.is_call()) {
                let mut call_core = Core::open_with(&db, call_runtime)?;
                let registry = Arc::clone(&registry);
                Some(thread::Builder::new().name("call-worker".into()).spawn(
                    move || -> Result<()> {
                        loop {
                            if !call_core.tick_lane(&registry, Lane::Call)? {
                                thread::sleep(Duration::from_millis(250));
                            }
                        }
                    },
                )?)
            } else {
                None
            };
            // Inbound phone messages (ADR 014): inbox polling and speech-to-text
            // on their own thread and connection, so a slow transcription never
            // holds printing or calls. Transcripts are never logged.
            let inbound_worker = if inbound_runtime.telephony.inbound {
                let poll = Duration::from_secs(u64::from(inbound_runtime.telephony.poll_s));
                let stt = neith_core::stt::build(&inbound_runtime.stt);
                println!(
                    "{}",
                    json!({"action":"inbound_started","stt":stt.name(),"poll_s":poll.as_secs()})
                );
                let mut inbound_core = Core::open_with(&db, inbound_runtime)?;
                inbound_core.set_recordings_dir(recordings.clone());
                Some(thread::Builder::new().name("inbound-worker".into()).spawn(
                    move || -> Result<()> {
                        let mut next_poll = Instant::now();
                        let mut last_error = None;
                        loop {
                            if Instant::now() >= next_poll {
                                next_poll = Instant::now() + poll;
                                let p = inbound_core.poll_inbox()?;
                                if p.received > 0 || p.error != last_error {
                                    println!(
                                        "{}",
                                        json!({"action":"inbox","received":p.received,"acked":p.acked,"error":p.error})
                                    );
                                }
                                last_error = p.error;
                            }
                            match inbound_core.transcribe(stt.as_ref())? {
                                Some(summary) => println!("{summary}"),
                                None => thread::sleep(Duration::from_millis(500)),
                            }
                        }
                    },
                )?)
            } else {
                None
            };
            let mut workers = vec![("call", call_worker), ("inbound", inbound_worker)];
            loop {
                for (name, worker) in &mut workers {
                    if worker.as_ref().is_some_and(|w| w.is_finished()) {
                        let result = worker
                            .take()
                            .map(|w| w.join())
                            .ok_or_else(|| anyhow::anyhow!("{name} worker missing"))?;
                        match result {
                            Ok(Err(e)) => bail!("{name} worker stopped: {e}"),
                            _ => bail!("{name} worker stopped"),
                        }
                    }
                }
                if let Some(result) = weather.as_mut().and_then(|w| w.poll(core.now())) {
                    println!("{}", json!({"action":"weather","result":result}));
                }
                let scheduled = core.schedule(&registry)?;
                if let Some(id) = scheduled.heartbeat {
                    println!(
                        "{}",
                        json!({"action":"heartbeat","event_id":id,"missed":scheduled.missed})
                    );
                }
                if let Some(counts) = &scheduled.retention {
                    println!("{}", json!({"action":"retention","counts":counts}));
                }
                for (id, decision) in &scheduled.reevaluated {
                    println!(
                        "{}",
                        json!({"action":"policy_reevaluated","event_id":id,"decision":decision})
                    );
                }
                for job in &scheduled.jobs {
                    println!("{job}");
                }
                for (id, behaviour, decision) in &scheduled.behaviours {
                    println!(
                        "{}",
                        json!({"action":"behaviour","behaviour":behaviour,"event_id":id,"decision":decision})
                    );
                }
                // Provider calls run here, outside any transaction (ADR 008).
                if let Some(c) = core.compose(&registry, connector.as_ref())? {
                    println!(
                        "{}",
                        json!({"action":"compose","event_id":c.event_id,"behaviour":c.behaviour,
                               "outcome":c.outcome,"provider_call":c.provider_call,"stored":c.stored})
                    );
                }
                // Phone dispositions: one model call each, no transaction open.
                if let Some(d) = core.dispose(&registry, connector.as_ref())? {
                    println!("{d}");
                }
                core.tick_lane(&registry, Lane::Print)?;
                thread::sleep(Duration::from_millis(250));
            }
        }
        "provider" => {
            let since = match &args[1..] {
                [usage] if usage == "usage" => None,
                [usage, flag, hours] if usage == "usage" && flag == "--since" => Some(
                    hours
                        .parse::<u32>()
                        .ok()
                        .filter(|h| (1..=87_600).contains(h))
                        .ok_or_else(|| anyhow::anyhow!("--since needs 1..=87600 hours"))?,
                ),
                _ => bail!("usage: machinectl provider usage [--since <hours>]"),
            };
            for row in core.provider_usage(since)? {
                println!("{row}");
            }
        }
        "memory" => {
            let (mut kind, mut n) = (None, 50);
            let mut rest = args[1..].iter();
            while let Some(arg) = rest.next() {
                if arg == "--kind" && kind.is_none() {
                    let k = rest
                        .next()
                        .filter(|k| matches!(k.as_str(), "spoken" | "suppressed" | "deferred"))
                        .ok_or_else(|| {
                            anyhow::anyhow!("--kind must be spoken, suppressed or deferred")
                        })?;
                    kind = Some(k.as_str());
                } else {
                    n = arg
                        .parse::<u32>()
                        .ok()
                        .filter(|n| (1..=10_000).contains(n))
                        .ok_or_else(|| anyhow::anyhow!("memory count must be 1..=10000"))?;
                }
            }
            for row in core.memory(kind, n)? {
                println!("{row}");
            }
        }
        "recordings" => match &args[1..] {
            [] => core.recordings(50)?.iter().for_each(|r| println!("{r}")),
            [n] => {
                let n = n
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=10_000).contains(n))
                    .ok_or_else(|| anyhow::anyhow!("recordings count must be 1..=10000"))?;
                core.recordings(n)?.iter().for_each(|r| println!("{r}"));
            }
            [delete, all] if delete == "delete" && all == "--all" => {
                let n = core.delete_all_recordings()?;
                println!("{}", json!({"action":"recordings_delete","deleted":n}));
            }
            [delete, id] if delete == "delete" => {
                ensure!(
                    neith_telephony_transport::RecordingMeta::valid_id(id),
                    "invalid recording ID"
                );
                let deleted = core.delete_recording(id)?;
                println!(
                    "{}",
                    json!({"action":"recording_delete","recording":id,"deleted":deleted})
                );
            }
            _ => bail!("usage: machinectl recordings [N] | recordings delete <id>|--all"),
        },
        "tools" => match &args[1..] {
            [] => println!("{}", core.tools_status()),
            [call, name, json_args] if call == "call" => {
                let tool_args: serde_json::Value = serde_json::from_str(json_args)
                    .map_err(|_| anyhow::anyhow!("tool args must be a JSON object"))?;
                ensure!(tool_args.is_object(), "tool args must be a JSON object");
                println!("{}", core.call_tool(name, &tool_args)?);
            }
            _ => bail!("usage: machinectl tools | tools call <name> <args-json>"),
        },
        "inject" => {
            let mut bytes = Vec::new();
            let reader: Box<dyn Read> = if args[1] == "-" {
                Box::new(std::io::stdin())
            } else {
                Box::new(std::fs::File::open(&args[1])?)
            };
            reader.take(16385).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 16384, "event document too large");
            // Parsing errors can contain submitted values. Never echo them to logs.
            let event: Event = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid event JSON"))?;
            let inserted = core.inject(&event, &registry, provider == "fake")?;
            println!(
                "{}",
                json!({"action":"inject","event_id":event.event_id,"result":if inserted {"recorded"} else {"deduplicated"}})
            );
        }
        "call" => {
            let call = neith_core::call::parse_args(&args[1..])?;
            ensure!(
                registry.get(&call.instrument).is_some_and(|i| i.is_call()),
                "not a configured call instrument"
            );
            let event = neith_core::call::call_event(&call.text, call.urgent, core.now())?;
            let id = event.event_id.to_string();
            core.inject_to(
                &event,
                &registry,
                provider == "fake",
                Some(&call.instrument),
            )?;
            let outcome = core
                .call_outcome(&id)?
                .ok_or_else(|| anyhow::anyhow!("call event missing"))?;
            println!(
                "{}",
                json!({"action":"call","event_id":id,"instrument":call.instrument,"urgent":call.urgent,
                       "decision":outcome["decision"],"state":outcome["state"]})
            );
            if let Some(wait) = call.wait_s {
                // The `run` worker places the call; this only watches the row.
                let deadline = Instant::now() + Duration::from_secs(wait);
                let mut outcome = outcome;
                while outcome["settled"] != true && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(500));
                    outcome = core
                        .call_outcome(&id)?
                        .ok_or_else(|| anyhow::anyhow!("call event missing"))?;
                }
                let waiting = if outcome["settled"] == true {
                    None
                } else {
                    core.status(&registry)?["events"]
                        .as_array()
                        .and_then(|rows| rows.iter().find(|r| r["event_id"] == id.as_str()))
                        .map(|r| r["waiting"].clone())
                };
                outcome["action"] = json!("call_result");
                outcome["waiting"] = json!(waiting);
                println!("{outcome}");
            }
        }
        "jobs" => neith_core::jobs::command(&mut core, &args)?,
        "status" => println!(
            "{}",
            serde_json::to_string_pretty(&core.status(&registry)?)?
        ),
        "pause" | "resume" => {
            core.pause(command == "pause")?;
            println!("{}", json!({"action":command}));
        }
        "retry" => {
            let id =
                uuid::Uuid::parse_str(&args[1]).map_err(|_| anyhow::anyhow!("invalid event ID"))?;
            println!(
                "{}",
                json!({"action":"retry","queued":core.retry(&id.to_string())?})
            );
        }
        "replay" => {
            let id =
                uuid::Uuid::parse_str(&args[1]).map_err(|_| anyhow::anyhow!("invalid event ID"))?;
            let out = match core.replay(&id.to_string())? {
                Some(delivery_id) => {
                    json!({"action":"replay","queued":true,"delivery_id":delivery_id})
                }
                None => json!({"action":"replay","queued":false}),
            };
            println!("{out}");
        }
        "explain" => {
            let id =
                uuid::Uuid::parse_str(&args[1]).map_err(|_| anyhow::anyhow!("invalid event ID"))?;
            let chain = core
                .explain(&id.to_string())?
                .ok_or_else(|| anyhow::anyhow!("unknown event ID"))?;
            println!("{}", serde_json::to_string_pretty(&chain)?);
        }
        "delivery" if args.len() == 3 => {
            let enabled = match args[1].as_str() {
                "enable" => true,
                "disable" => false,
                _ => bail!("usage: machinectl delivery enable|disable <instrument-id>"),
            };
            core.set_delivery(&registry, &args[2], enabled)?;
            let action = if enabled {
                "delivery_enable"
            } else {
                "delivery_disable"
            };
            println!(
                "{}",
                json!({"action":action,"instrument":args[2],"delivery_enabled":enabled})
            );
        }
        "delivery" => println!(
            "{}",
            json!({"action":"delivery","instruments":core.delivery(&registry)?})
        ),
        "audit" => {
            let n = match args.get(1) {
                None => 50,
                Some(n) => n
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=10_000).contains(n))
                    .ok_or_else(|| anyhow::anyhow!("audit count must be 1..=10000"))?,
            };
            for row in core.audit(n)? {
                println!("{row}");
            }
        }
        // Owner page: injects owner messages through Core; never claims or dispatches.
        "dashboard" => neith_core::dashboard::run(core, registry, provider == "fake")?,
        "health" => ensure!(core.healthy()?, "worker heartbeat stale"),
        _ => bail!("unknown command; run machinectl help"),
    }
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{}", json!({"level":"error","message":error.to_string()}));
        std::process::exit(1);
    }
}
