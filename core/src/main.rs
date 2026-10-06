use anyhow::{bail, ensure, Result};
use neith_contracts::Event;
use neith_core::{Core, Registry};
use serde_json::json;
use std::{env, io::Read, path::PathBuf, thread, time::Duration};
fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let command = args.first().map(String::as_str).unwrap_or("help");
    if command == "help" {
        println!("machinectl run | inject <json-file|-> | status | instruments | pause | resume | retry <event-id> | health");
        return Ok(());
    }
    let expected = if matches!(command, "inject" | "retry") {
        2
    } else {
        1
    };
    ensure!(args.len() == expected, "invalid command arguments");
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
    let provider = env::var("NEITH_PROVIDER").unwrap_or_else(|_| "disabled".into());
    ensure!(
        matches!(provider.as_str(), "disabled" | "fake"),
        "provider must be disabled or fake"
    );
    let mut core = Core::open(&db)?;
    match command {
        "run" => {
            println!(
                "{}",
                json!({"action":"started","schema_version":1,"provider":provider,"instrument_config":config_source})
            );
            loop {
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
        "status" => println!("{}", serde_json::to_string_pretty(&core.status()?)?),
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
