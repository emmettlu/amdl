mod config;
mod download;
mod fairplay;
mod fairplay_mp4;
mod flac;
mod wrapper;
mod wrapper_install;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use config::Config;
use download::{Codec, Download};
use futures_lite::future::race;
use ntex::{
    SharedCfg,
    rt::{
        Arbiter,
        signals::{Signal, signal},
        spawn_blocking,
    },
    web::{self, App, HttpResponse, HttpServer},
};
use sonic_rs::json;
use std::{
    io::{self, IsTerminal, Write},
    path::PathBuf,
};

#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Configuration file (defaults to ~/.config/amdl/config.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the local Apple Music runtime.
    Wrapper {
        #[command(subcommand)]
        command: WrapperCommand,
    },
    /// Download a song or an album through the configured Apple Music wrapper.
    Download {
        url: Box<str>,
        #[arg(long, value_enum, default_value = "alac")]
        codec: Codec,
    },
    /// Serve the download API.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: std::net::SocketAddr,
    },
}

#[derive(Subcommand)]
enum WrapperCommand {
    /// Download the local runtime or use an existing ZIP.
    Install {
        #[arg(long)]
        archive: Option<PathBuf>,
    },
    /// Sign in to the configured local runtime.
    Login { username: Box<str> },
    /// Start the local wrapper and read Apple Music links from stdin.
    Run {
        /// Audio format for links entered in this session.
        #[arg(long, value_enum, default_value = "alac")]
        codec: Codec,
        /// Run the wrapper service in the foreground without reading links.
        #[arg(long)]
        no_repl: bool,
    },
    /// Query the runtime's session status.
    Status,
}

#[derive(Clone)]
struct Api {
    config: Config,
    worker: Arbiter,
}

impl web::State for Api {
    type Error = web::DefaultError;
}

async fn wrapper_status(api: &Api, _: ()) -> HttpResponse {
    match wrapper::status(&api.config).await {
        Ok(Some(status)) => HttpResponse::Ok()
            .header("Cache-Control", "no-store")
            .json(&status),
        Ok(None) => HttpResponse::BadGateway()
            .json(&json!({"error": "No wrapper service is listening at the configured address"})),
        Err(e) => HttpResponse::BadGateway().json(&json!({"error": format!("{e:#}")})),
    }
}

async fn create(api: &Api, _: (), request: web::types::Json<Download>) -> HttpResponse {
    let source = match download::source(&request.url) {
        Ok(source) => source,
        Err(e) => return HttpResponse::BadRequest().json(&json!({"error": e.to_string()})),
    };
    match download::run(&api.config, &api.worker, source, request.codec).await {
        Ok(output) => HttpResponse::Created().json(&output),
        Err(e) => HttpResponse::BadGateway().json(&json!({"error": format!("{e:#}")})),
    }
}

async fn download_and_print(
    config: &Config,
    worker: &Arbiter,
    source: download::Source,
    codec: Codec,
) -> Result<()> {
    match download::run(config, worker, source, codec).await? {
        download::Output::Song { path } => println!("{}", path.display()),
        download::Output::Album { paths } => {
            for path in paths {
                println!("{}", path.display());
            }
        }
    }
    Ok(())
}

async fn read_links(config: &Config, worker: &Arbiter, codec: Codec) -> Result<()> {
    let show_prompt = io::stdin().is_terminal();
    if show_prompt {
        eprintln!("Enter Apple Music links separated by spaces. Type exit to quit.");
    }
    loop {
        if show_prompt {
            eprint!("amdl> ");
            io::stderr().flush()?;
        }
        let line = spawn_blocking(|| {
            let mut line = String::new();
            let len = io::stdin().read_line(&mut line)?;
            Ok::<_, io::Error>((len != 0).then_some(line))
        })
        .await??;
        let Some(line) = line else { return Ok(()) };
        if line.trim() == "exit" {
            return Ok(());
        }
        for url in line.split_whitespace() {
            let result = match download::source(url) {
                Ok(source) => download_and_print(config, worker, source, codec).await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                eprintln!("{url}: {error:#}");
            }
        }
    }
}

async fn wrapper_repl(config: &Config, codec: Codec) -> Result<()> {
    let worker = Arbiter::with_name("amdl-media".into());
    let result = race(
        async {
            match wrapper::Managed::interactive(config).await? {
                Some(mut runtime) => {
                    race(read_links(config, &worker, codec), runtime.wait_for_exit()).await
                }
                None => read_links(config, &worker, codec).await,
            }
        },
        async {
            while let Ok(signals) = signal().await {
                if signals
                    .iter()
                    .any(|sig| matches!(sig, Signal::Int | Signal::Term))
                {
                    return Ok(());
                }
            }
            bail!("wrapper signal handler stopped")
        },
    )
    .await;
    worker.stop();
    result
}

#[ntex::main(signals = true)]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
        Command::Wrapper {
            command: WrapperCommand::Install { archive },
        } => {
            let launcher =
                wrapper_install::install(archive.as_deref(), config.download_concurrency).await?;
            println!("{}", launcher.display());
        }
        Command::Wrapper {
            command: WrapperCommand::Login { username },
        } => {
            wrapper::login(&config, &username).await?;
        }
        Command::Wrapper {
            command: WrapperCommand::Run { codec, no_repl },
        } => {
            if no_repl {
                wrapper::run(&config).await?;
            } else {
                wrapper_repl(&config, codec).await?;
            }
        }
        Command::Wrapper {
            command: WrapperCommand::Status,
        } => {
            if let Some(status) = wrapper::status(&config).await? {
                println!("{}", sonic_rs::to_string(&status)?);
            } else {
                println!(
                    "No wrapper service is listening at the configured address. For a local wrapper, run `amdl wrapper run`."
                );
            }
        }
        Command::Download { url, codec } => {
            let source = download::source(&url)?;
            let _runtime = wrapper::Managed::start(&config).await?;
            let worker = Arbiter::with_name("amdl-media".into());
            let result = download_and_print(&config, &worker, source, codec).await;
            worker.stop();
            result?;
        }
        Command::Serve { listen } => {
            let _runtime = wrapper::Managed::start(&config).await?;
            let worker = Arbiter::with_name("amdl-media".into());
            let api = Api {
                config,
                worker: worker.clone(),
            };
            let server = HttpServer::new(async move |_| {
                App::<Api>::new()
                    .route(
                        "/api/v1/wrapper/status",
                        web::get().to_with_state(wrapper_status),
                    )
                    .route("/api/v1/downloads", web::post().to_with_state(create))
                    .build_with(api.clone())
            })
            .workers(1)
            .bind(listen, SharedCfg::new("amdl"));
            let result = match server {
                Ok(server) => server.run().await,
                Err(error) => Err(error),
            };
            worker.stop();
            result?;
        }
    }
    Ok(())
}
