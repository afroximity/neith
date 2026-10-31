use anyhow::{bail, ensure, Result};
use neith_contracts::Event;
use neith_core::{Core, Registry, RuntimeConfig, SCHEMA_VERSION};
use serde_json::json;
use std::{env, io::Read, path::PathBuf, thread, time::Duration};
fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");
    if command == "help" {
        println!("machinectl run | inject <json-file|-> | status | instruments | probe <instrument-id> | pause | resume | retry <event-id> | replay <event-id> | explain <event-id> | delivery [enable|disable <instrument-id>] | audit [N] | health");
        println!("machinectl dashboard   (owner page on 0.0.0.0:8080; Compose publishes it on 127.0.0.1:8080 only)");
        println!("machinectl scenario run <file.yaml> [--preview] | scenario replay <name> | demo printer [--preview] [--wait <seconds>]");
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
    let arguments_ok = match command {
        "inject" | "retry" | "replay" | "explain" => args.len() == 2,
        // Subcommands and flags are checked by `neith_core::demo::command`.
        "scenario" | "demo" => (2..=5).contains(&args.len()),
        "delivery" => matches!(args.len(), 1 | 3),
        "audit" => matches!(args.len(), 1 | 2),
        _ => args.len() == 1,
    };
    ensure!(arguments_ok, "invalid command arguments");
    let db = PathBuf::from(env::var("NEITH_DB").unwrap_or_else(|_| "var/state/neith.db".into()));
    let output = PathBuf::from(env::var("NEITH_OUTPUT").unwrap_or_else(|_| "var/output".into()));
    let config = PathBuf::from(
        env::var("NEITH_INSTRUMENTS").unwrap_or_else(|_| "config/instruments.toml".into()),
    );
    let (registry, config_source) = Registry::load(&config, &output)?;
    if command == "instruments" {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"config": config_source, "instruments": registry.describe()})
            )?
        );
        return Ok(());
    }
    let (runtime, runtime_source) = RuntimeConfig::load(&PathBuf::from(
        env::var("NEITH_CONFIG").unwrap_or_else(|_| "config/neith.toml".into()),
    ))?;
    let provider = env::var("NEITH_PROVIDER").unwrap_or_else(|_| "disabled".into());
    ensure!(
        matches!(provider.as_str(), "disabled" | "fake"),
        "provider must be disabled or fake"
    );
    if matches!(command, "scenario" | "demo") {
        // Before `Core::open`: `--preview` must not create or touch the database.
        return neith_core::demo::command(&args, &registry, provider == "fake", &db, &runtime);
    }
    let schedule = runtime.describe();
    let mut core = Core::open_with(&db, runtime)?;
    match command {
        "run" => {
            println!(
                "{}",
                json!({"action":"started","schema_version":SCHEMA_VERSION,"provider":provider,"instrument_config":config_source,
                       "runtime_config":runtime_source,"schedule":schedule})
            );
            // Exactly one `run` worker per database: jobs left `dispatching` by a
            // dead worker become dead letters here, never automatic resends.
            core.recover()?;
            loop {
                let scheduled = core.schedule(&registry)?;
                if let Some(id) = scheduled.heartbeat {
                    println!(
                        "{}",
                        json!({"action":"heartbeat","event_id":id,"missed":scheduled.missed})
                    );
                }
                for (id, decision) in &scheduled.reevaluated {
                    println!(
                        "{}",
                        json!({"action":"policy_reevaluated","event_id":id,"decision":decision})
                    );
                }
                core.tick(&registry)?;
                thread::sleep(Duration::from_millis(250));
            }
        }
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
