use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use great_machine::engine::{Config, Credentials, Engine};
use great_machine::{Clock, store, web};

const USAGE: &str = "Usage: great-machine [--port 8765] [--data-dir PATH]";

#[tokio::main]
async fn main() -> ExitCode {
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let mut port: u16 = 8765;
    let mut data = None;
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match (argument.as_str(), arguments.next()) {
            ("--port", Some(value)) => port = value.parse()?,
            ("--data-dir", Some(value)) => data = Some(PathBuf::from(value)),
            _ => return Err(USAGE.into()),
        }
    }
    let data = match data {
        Some(data) => data,
        None => {
            let base = std::env::var_os("LOCALAPPDATA")
                .or_else(|| std::env::var_os("HOME"))
                .ok_or("Set --data-dir; no local application data directory was found.")?;
            PathBuf::from(base).join("GreatMachine")
        }
    };
    store::protect_directory(&data)?;
    let database = store::open(&data.join("great-machine.db"))?;

    let engine = Arc::new(Engine::new(
        "https://api.github.com",
        Credentials::GitHubCli,
        database,
        Clock::default(),
        Config::default(),
    )?);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let frontend = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dist");
    let router = web::router(engine.clone(), frontend, port);
    println!("Great Machine is running at http://127.0.0.1:{port}/  (Ctrl+C to stop)");
    tokio::spawn(engine.run());
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
