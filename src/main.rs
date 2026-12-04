mod config;
mod download;
mod fairplay;
mod fairplay_mp4;
mod flac;
mod wrapper;
mod wrapper_install;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use download::{Codec, Download};
use ntex::{
    SharedCfg,
    rt::Arbiter,
    web::{self, App, HttpResponse, HttpServer},
};
use sonic_rs::json;
use std::path::PathBuf;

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
    /// Install the upstream QEMU runtime for this operating system and architecture.
    Install {
        #[arg(long)]
        archive: Option<PathBuf>,
    },
    /// Sign in to the configured local runtime.
    Login { username: Box<str> },
    /// Run the local wrapper in the foreground.
    Run,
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

#[ntex::main(signals = true)]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
        Command::Wrapper {
            command: WrapperCommand::Install { archive },
        } => {
            let path = wrapper_install::install(archive.as_deref())?;
            println!("{}", path.display());
        }
        Command::Wrapper {
            command: WrapperCommand::Login { username },
        } => {
            wrapper::login(&config, &username)?;
        }
        Command::Wrapper {
            command: WrapperCommand::Run,
        } => wrapper::run(&config)?,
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
            let result = download::run(&config, &worker, source, codec).await;
            worker.stop();
            match result? {
                download::Output::Song { path } => println!("{}", path.display()),
                download::Output::Album { paths } => {
                    for path in paths {
                        println!("{}", path.display());
                    }
                }
            }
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
