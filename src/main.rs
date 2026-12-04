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
    web::{self, App, HttpResponse, HttpServer},
};
use serde_json::json;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version)]
struct Cli {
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
        url: String,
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
    Login { username: String },
    /// Run the local wrapper in the foreground.
    Run,
    /// Query the runtime's session status.
    Status,
}

async fn wrapper_status(config: &Config) -> HttpResponse {
    match wrapper::status(config).await {
        Ok(status) => HttpResponse::Ok()
            .header("Cache-Control", "no-store")
            .json(&status),
        Err(e) => HttpResponse::BadGateway().json(&json!({"error": format!("{e:#}")})),
    }
}

async fn create(request: web::types::Json<Download>, config: &Config) -> HttpResponse {
    let source = match download::source(&request.url) {
        Ok(source) => source,
        Err(e) => return HttpResponse::BadRequest().json(&json!({"error": e.to_string()})),
    };
    match download::run(config, source, request.codec).await {
        Ok(output) => HttpResponse::Created().json(&output),
        Err(e) => HttpResponse::BadGateway().json(&json!({"error": format!("{e:#}")})),
    }
}

#[ntex::main(signals = true)]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = Config::load(cli.config.as_deref())?;
    match cli.command {
        Command::Wrapper {
            command: WrapperCommand::Install { archive },
        } => {
            let path =
                blocking::unblock(move || wrapper_install::install(archive.as_deref())).await?;
            println!("{}", path.display());
        }
        Command::Wrapper {
            command: WrapperCommand::Login { username },
        } => {
            wrapper::login(&config, username).await?;
        }
        Command::Wrapper {
            command: WrapperCommand::Run,
        } => wrapper::run(&config).await?,
        Command::Wrapper {
            command: WrapperCommand::Status,
        } => {
            println!(
                "{}",
                serde_json::to_string(&wrapper::status(&config).await?)?
            );
        }
        Command::Download { url, codec } => {
            let source = download::source(&url)?;
            let _runtime = wrapper::Managed::start(&config).await?;
            match download::run(&config, source, codec).await? {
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
            HttpServer::new(async move |_| {
                let settings = config.clone();
                let wrapper_settings = config.clone();
                App::new()
                    .route(
                        "/api/v1/wrapper/status",
                        web::get().to(move || {
                            let config = wrapper_settings.clone();
                            async move { wrapper_status(&config).await }
                        }),
                    )
                    .route(
                        "/api/v1/downloads",
                        web::post().to(move |request| {
                            let settings = settings.clone();
                            async move { create(request, &settings).await }
                        }),
                    )
            })
            .bind(listen, SharedCfg::new("amdl"))?
            .run()
            .await?;
        }
    }
    Ok(())
}
