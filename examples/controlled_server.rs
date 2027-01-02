//! The real application connected to a simulated GitHub, for browser tests, workload
//! measurement and manual checks of account and failure handling. Uses no credentials,
//! keeps its database in memory and never contacts github.com.
//!
//! Change the simulation by POSTing JSON to `<github>/control`, for example
//! `{"action": "switch_account", "login": "hubot"}`.

#[path = "../tests/support/fake_github.rs"]
mod fake_github;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fake_github::{World, now};
use great_machine::engine::{Config, Credentials, Engine};
use great_machine::{Clock, store, web};

const DAY: i64 = 86_400_000;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut port: u16 = 8766;
    let mut github_port: u16 = 8767;
    let mut repositories: usize = 5;
    let mut issues: usize = 100;
    let mut select = true;
    let mut data_directory = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        let mut value = || arguments.next().ok_or("missing argument value");
        match argument.as_str() {
            "--port" => port = value()?.parse()?,
            "--github-port" => github_port = value()?.parse()?,
            "--repositories" => repositories = value()?.parse()?,
            "--issues" => issues = value()?.parse()?,
            "--no-selection" => select = false,
            "--data-dir" => data_directory = Some(PathBuf::from(value()?)),
            other => return Err(format!("unknown argument {other}").into()),
        }
    }
    let database = data_directory.map_or_else(
        || PathBuf::from(":memory:"),
        |directory| directory.join("controlled.db"),
    );

    let mut world = World::default();
    let names: Vec<String> = (1..=repositories)
        .map(|index| format!("acme/repo-{index}"))
        .collect();
    for (index, name) in names.iter().enumerate() {
        world.repository(name, index % 2 == 1);
        populate(&mut world, name, issues);
    }
    let token = world.token.clone();
    let world = Arc::new(Mutex::new(world));
    let github = fake_github::serve(world, github_port).await;

    let engine = Arc::new(Engine::new(
        &format!("http://{github}"),
        Credentials::Shared(token),
        store::open(&database)?,
        Clock::default(),
        Config::default(),
    )?);
    engine.refresh_identity().await;
    if select {
        for name in &names {
            engine.add_repository(name).await?;
        }
    }

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let port = listener.local_addr()?.port();
    let frontend = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dist");
    let router = web::router(engine.clone(), frontend, port);
    println!(
        "{}",
        serde_json::json!({
            "app": format!("http://127.0.0.1:{port}"),
            "github": format!("http://{github}"),
        })
    );
    tokio::spawn(engine.run());
    axum::serve(listener, router).await?;
    Ok(())
}

/// A spread of ages and states: every tenth issue needs a person, every third is closed.
fn populate(world: &mut World, name: &str, issues: usize) {
    for index in 0..issues {
        let created = now() - (1 + index as i64 % 100) * DAY;
        let labels: &[&str] = if index % 10 == 0 {
            &["wayfinder:grilling"]
        } else {
            &["bug"]
        };
        let title = format!("{name} sample issue {}", index + 1);
        let number = world.open(name, &title, labels, created);
        if index % 3 == 2 {
            world.close(name, number, created + DAY / 2);
        }
    }
}
