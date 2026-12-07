use std::io::{self, IsTerminal, Write};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use lumine2_client_rs::api::Stop;
use lumine2_client_rs::config::{Options, Settings};
use lumine2_client_rs::run::{Event, run};

fn main() -> Result<()> {
    let mut options = Options::parse();
    if let Some(path) = &options.vision_replay {
        println!(
            "{}",
            serde_json::to_string_pretty(&lumine2_client_rs::replay::run(path)?)?
        );
        return Ok(());
    }
    if let [baseline, agent] = options.vision_compare.as_slice() {
        println!(
            "{}",
            serde_json::to_string_pretty(&lumine2_client_rs::replay::compare(baseline, agent)?)?
        );
        return Ok(());
    }
    let settings = Settings::load()?;
    if options.game.is_none() {
        ensure!(
            io::stdin().is_terminal(),
            "Pass --game when running without a terminal"
        );
        let names = settings.games.keys().collect::<Vec<_>>();
        for (index, name) in names.iter().enumerate() {
            eprintln!("{}  {name}", index + 1);
        }
        loop {
            eprint!("Game number or name: ");
            io::stderr().flush()?;
            let mut name = String::new();
            ensure!(io::stdin().read_line(&mut name)? != 0, "No game selected");
            let name = name.trim();
            let selected = name
                .parse::<usize>()
                .ok()
                .and_then(|index| index.checked_sub(1))
                .and_then(|index| names.get(index).map(|name| (*name).as_str()))
                .unwrap_or(name);
            if settings.games.contains_key(selected) || (options.vision_api && !selected.is_empty())
            {
                options.game = Some(selected.to_owned());
                break;
            }
            eprintln!("Choose a game from the list.");
        }
    }
    let plan = settings.prepare(options)?;
    let stop = Stop::default();
    let interrupt = stop.clone();
    ctrlc::set_handler(move || interrupt.cancel()).context("Cannot install Ctrl+C handler")?;
    if plan.screenshot.is_none() {
        eprintln!("Execution log: {}", plan.log.display());
    }
    run(settings, plan, stop, |event| match event {
        Event::Status(message) => eprintln!("{message}"),
        Event::Step(step) => println!("{step}"),
        Event::Screenshot(result) => println!("{}", result["decision"]),
    })
}
